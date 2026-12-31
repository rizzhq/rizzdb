//! Bounded CTE DAG lowering, `[NOT] MATERIALIZED` & volatility-aware inlining, derived-table
//! flattening, and AST traversal helpers.
//!
//! Grounded in PostgreSQL (`subselect.c`), DuckDB (`cte_inlining.cpp`), and CockroachDB
//! (`optbuilder/with.go`):
//! - Recursive CTEs, `AS MATERIALIZED` CTEs, and volatile CTEs are never inlined — they are
//!   evaluated once into a shared spillable [`super::CteSpool`].
//! - Default CTEs are inlined by move only when `ref_count == 1 && !recursive && !volatile`.
//! - `AS NOT MATERIALIZED` CTEs are inlined only while non-volatile and total expanded AST nodes
//!   stay within [`MAX_CTE_INLINE_NODES`].

use rizzdb_sql::{
    BoundCte, BoundFrom, BoundOrderTarget, BoundProjection, BoundSelect, BoundUnionBranch,
    CteMaterialized, JoinKind, TypedExpr,
};

/// Maximum total AST nodes allowed across inlined CTE expansions before falling back to a shared
/// materialized [`super::CteSpool`] (prevents exponential diamond-DAG blowup under
/// `NOT MATERIALIZED`).
const MAX_CTE_INLINE_NODES: usize = 2_048;

/// Entry in the lexical CTE scope during DAG lowering:
/// - `Inlined(Option<BoundSelect>, u16)`: inlineable CTE (moved out on single use, cloned on
///   bounded `NOT MATERIALIZED` multi-use) plus its defining nesting level.
/// - `Materialized`: kept on the enclosing `BoundSelect::ctes` and read via `BoundFrom::CteRef`.
enum ScopeEntry {
    Inlined {
        query: Option<Box<BoundSelect>>,
        move_once: bool,
        defined_level: u16,
    },
    Materialized,
}

type CteScope = Vec<(String, ScopeEntry)>;

/// Lowers `WITH` clauses in `s` into a bounded CTE DAG:
/// - Single-use non-volatile default CTEs are inlined by move.
/// - Multi-use, `MATERIALIZED`, volatile, recursive, or node-cap-exceeding CTEs remain on
///   `s.ctes` and are executed once into a shared spillable [`super::CteSpool`].
///
/// Returns `None` if a `CteRef` names no CTE in scope.
pub(crate) fn inline_ctes(s: &BoundSelect) -> Option<BoundSelect> {
    let mut s = s.clone();
    let mut expanded_nodes = 0usize;
    lower_ctes(&mut s, &mut Vec::new(), 0, &mut expanded_nodes).then_some(s)
}

fn lower_ctes(
    s: &mut BoundSelect,
    scope: &mut CteScope,
    level: u16,
    expanded_nodes: &mut usize,
) -> bool {
    let depth = scope.len();
    let raw_ctes = std::mem::take(&mut s.ctes);
    let mut kept_ctes: Vec<BoundCte> = Vec::new();

    for idx in 0..raw_ctes.len() {
        let mut cte = raw_ctes[idx].clone();
        if cte.recursive {
            if !lower_ctes(&mut cte.query, scope, level + 1, expanded_nodes) {
                scope.truncate(depth);
                return false;
            }
            scope.push((cte.name.clone(), ScopeEntry::Materialized));
            if let Some(rec) = &mut cte.recursive_term
                && !lower_ctes(rec, scope, level + 1, expanded_nodes)
            {
                scope.truncate(depth);
                return false;
            }
            kept_ctes.push(cte);
            continue;
        }

        if !lower_ctes(&mut cte.query, scope, level + 1, expanded_nodes) {
            scope.truncate(depth);
            return false;
        }

        let refs = count_cte_refs_after(&cte.name, &raw_ctes[idx + 1..], s);
        let volatile = cte.is_volatile();
        let nodes = select_node_count(&cte.query);

        let should_inline = match cte.materialized {
            CteMaterialized::Materialized => false,
            CteMaterialized::Default => {
                !volatile
                    && refs == 1
                    && expanded_nodes.saturating_add(nodes) <= MAX_CTE_INLINE_NODES
            }
            CteMaterialized::NotMaterialized => {
                !volatile
                    && refs > 0
                    && expanded_nodes.saturating_add(nodes.saturating_mul(refs))
                        <= MAX_CTE_INLINE_NODES
            }
        };

        if refs == 0 && !volatile && cte.materialized != CteMaterialized::Materialized {
            // Unreferenced pure CTE: register as materialized placeholder if shadowed later,
            // no execution needed.
            continue;
        }

        if should_inline {
            *expanded_nodes = expanded_nodes.saturating_add(nodes.saturating_mul(refs));
            scope.push((
                cte.name,
                ScopeEntry::Inlined {
                    query: Some(Box::new(cte.query)),
                    move_once: refs == 1,
                    defined_level: level,
                },
            ));
        } else {
            scope.push((cte.name.clone(), ScopeEntry::Materialized));
            kept_ctes.push(cte);
        }
    }

    s.ctes = kept_ctes;
    let mut ok = lower_relation(s.from.as_mut(), scope, level, expanded_nodes);
    for j in &mut s.joins {
        ok &= lower_relation(Some(&mut j.right), scope, level, expanded_nodes);
    }
    for u in &mut s.unions {
        ok &= lower_ctes(&mut u.select, scope, level, expanded_nodes);
    }
    for_each_expr_mut(s, &mut |e| {
        ok &= lower_expr(e, scope, level, expanded_nodes);
    });
    scope.truncate(depth);
    ok
}

fn lower_relation(
    f: Option<&mut BoundFrom>,
    scope: &mut CteScope,
    level: u16,
    expanded_nodes: &mut usize,
) -> bool {
    match f {
        Some(BoundFrom::CteRef {
            cte_name,
            qualifier,
            columns,
        }) => {
            let Some((_, entry)) = scope.iter_mut().rev().find(|(n, _)| n == cte_name) else {
                return false;
            };
            match entry {
                ScopeEntry::Materialized => true,
                ScopeEntry::Inlined {
                    query,
                    move_once,
                    defined_level,
                } => {
                    let mut q = if *move_once {
                        let Some(moved) = query.take() else {
                            return false;
                        };
                        moved
                    } else {
                        let Some(cloned) = query.clone() else {
                            return false;
                        };
                        cloned
                    };
                    shift_outer(&mut q, level - *defined_level);
                    let derived = BoundFrom::Subquery {
                        query: q,
                        qualifier: qualifier.clone(),
                        columns: columns.clone(),
                    };
                    *f.expect("matched") = derived;
                    true
                }
            }
        }
        Some(BoundFrom::Subquery { query, .. }) => {
            lower_ctes(query, scope, level + 1, expanded_nodes)
        }
        _ => true,
    }
}

fn lower_expr(
    e: &mut TypedExpr,
    scope: &mut CteScope,
    level: u16,
    expanded_nodes: &mut usize,
) -> bool {
    let mut ok = true;
    if let Some(sub) = subquery_mut(e) {
        ok &= lower_ctes(sub, scope, level + 1, expanded_nodes);
    }
    e.for_each_child_mut(|c| ok &= lower_expr(c, scope, level, expanded_nodes));
    ok
}

/// Counts references to `name` in subsequent sibling CTEs and in `body`, stopping on shadowing.
fn count_cte_refs_after(name: &str, later_ctes: &[BoundCte], body: &BoundSelect) -> usize {
    let mut total = 0usize;
    for cte in later_ctes {
        if cte.name == name {
            return total;
        }
        total += count_refs_in_select(name, &cte.query);
        if let Some(rec) = &cte.recursive_term {
            total += count_refs_in_select(name, rec);
        }
    }
    total + count_refs_in_select_body(name, body)
}

fn count_refs_in_select(name: &str, s: &BoundSelect) -> usize {
    let mut total = 0usize;
    for cte in &s.ctes {
        if cte.name == name {
            if !cte.recursive {
                total += count_refs_in_select(name, &cte.query);
            }
            return total;
        }
        total += count_refs_in_select(name, &cte.query);
        if let Some(rec) = &cte.recursive_term {
            total += count_refs_in_select(name, rec);
        }
    }
    total + count_refs_in_select_body(name, s)
}

fn count_refs_in_select_body(name: &str, s: &BoundSelect) -> usize {
    let mut total = 0usize;
    if let Some(f) = &s.from {
        total += count_refs_in_from(name, f);
    }
    for j in &s.joins {
        total += count_refs_in_from(name, &j.right);
    }
    for u in &s.unions {
        total += count_refs_in_select(name, &u.select);
    }
    for_each_expr(s, &mut |e| total += count_refs_in_expr(name, e));
    total
}

fn count_refs_in_from(name: &str, f: &BoundFrom) -> usize {
    match f {
        BoundFrom::CteRef { cte_name, .. } => usize::from(cte_name == name),
        BoundFrom::Subquery { query, .. } => count_refs_in_select(name, query),
        BoundFrom::TableFunc { args, .. } => args.iter().map(|a| count_refs_in_expr(name, a)).sum(),
        BoundFrom::Table { .. } | BoundFrom::Virtual { .. } => 0,
    }
}

fn count_refs_in_expr(name: &str, e: &TypedExpr) -> usize {
    let mut total = 0usize;
    if let Some(sub) = subquery_of(e) {
        total += count_refs_in_select(name, sub);
    }
    e.for_each_child(|c| total += count_refs_in_expr(name, c));
    total
}

fn select_node_count(s: &BoundSelect) -> usize {
    let mut count = 1usize + s.joins.len() + s.projections.len();
    for cte in &s.ctes {
        count = count.saturating_add(select_node_count(&cte.query));
        if let Some(rec) = &cte.recursive_term {
            count = count.saturating_add(select_node_count(rec));
        }
    }
    if let Some(BoundFrom::Subquery { query, .. }) = &s.from {
        count = count.saturating_add(select_node_count(query));
    }
    for j in &s.joins {
        if let BoundFrom::Subquery { query, .. } = &j.right {
            count = count.saturating_add(select_node_count(query));
        }
    }
    for u in &s.unions {
        count = count.saturating_add(select_node_count(&u.select));
    }
    for_each_expr(s, &mut |e| count = count.saturating_add(expr_node_count(e)));
    count
}

fn expr_node_count(e: &TypedExpr) -> usize {
    let mut count = 1usize;
    if let Some(sub) = subquery_of(e) {
        count = count.saturating_add(select_node_count(sub));
    }
    e.for_each_child(|c| count = count.saturating_add(expr_node_count(c)));
    count
}

/// Merges into `s` each derived table it reads (outermost last) whose statement only renames
/// and filters one table's columns (skipping volatile subqueries).
pub(crate) fn flatten_derived(s: &mut BoundSelect) {
    let Some(BoundFrom::Subquery { query, .. }) = &mut s.from else {
        return;
    };
    flatten_derived(query);
    let q = &**query;
    let renames = matches!(q.from, Some(BoundFrom::Table { .. }))
        && q.joins.is_empty()
        && q.ctes.is_empty()
        && !q.distinct
        && q.distinct_on.is_empty()
        && !q.is_volatile()
        && q.group_by.is_empty()
        && q.having.is_none()
        && q.order_by.is_empty()
        && q.limit.is_none()
        && q.offset.is_none()
        && q.limit_expr.is_none()
        && q.offset_expr.is_none()
        && !q.fetch_with_ties
        && q.unions.is_empty()
        && q.outer_refs.is_empty()
        && q.filter.as_ref().is_none_or(|f| !reads_subquery(f))
        && q.projections
            .iter()
            .all(|p| matches!(&p.expr, TypedExpr::Column(b) if b.depth == 0));
    let mut plain =
        s.joins.is_empty() && s.joins.iter().all(|j| !j.lateral) && s.outer_refs.is_empty();
    for_each_expr_mut(s, &mut |e| plain &= !reads_subquery(e));
    if !renames || !plain {
        return;
    }
    let Some(BoundFrom::Subquery { query, .. }) = s.from.take() else {
        unreachable!("matched above");
    };
    let q = *query;
    let outputs: Vec<TypedExpr> = q.projections.into_iter().map(|p| p.expr).collect();
    for_each_expr_mut(s, &mut |e| renamed(e, &outputs));
    s.from = q.from;
    s.input_scope = q.input_scope;
    s.filter = match (q.filter, s.filter.take()) {
        (Some(a), Some(b)) => Some(TypedExpr::And(Box::new(a), Box::new(b))),
        (a, b) => a.or(b),
    };
}

fn renamed(e: &mut TypedExpr, outputs: &[TypedExpr]) {
    if let TypedExpr::Column(b) = e
        && b.depth == 0
    {
        *e = outputs[b.slot.0].clone();
        return;
    }
    e.for_each_child_mut(|c| renamed(c, outputs));
}

fn reads_subquery(e: &TypedExpr) -> bool {
    let mut found = false;
    crate::select::walk(e, |n| found |= subquery_of(n).is_some());
    found
}

/// Wraps every arm of `s`'s `UNION` in a derived table so `select::plan` plans each arm through
/// `subquery::plan` (handling correlated subqueries inside arms).
pub(crate) fn arms_derived(s: &BoundSelect) -> BoundSelect {
    let mut first = s.clone();
    let unions = std::mem::take(&mut first.unions);
    first.order_by.clear();
    first.limit = None;
    first.offset = None;
    first.limit_expr = None;
    first.offset_expr = None;
    first.fetch_with_ties = false;
    let mut out = derived(first);
    out.order_by = s.order_by.clone();
    out.limit = s.limit;
    out.offset = s.offset;
    out.limit_expr = s.limit_expr.clone();
    out.offset_expr = s.offset_expr.clone();
    out.fetch_with_ties = s.fetch_with_ties;
    out.output_schema = s.output_schema.clone();
    out.unions = unions
        .into_iter()
        .map(|u| BoundUnionBranch {
            op: u.op,
            all: u.all,
            select: derived(u.select),
        })
        .collect();
    out
}

fn derived(mut arm: BoundSelect) -> BoundSelect {
    let cols = arm.output_schema.clone();
    let scope_id = arm.input_scope.scope_id;
    let input_scope = rizzdb_sql::BindScope::from_meta(scope_id, &cols, &[]);
    let projections: Vec<BoundProjection> = cols
        .iter()
        .enumerate()
        .map(|(slot, (name, dt))| BoundProjection {
            name: name.clone(),
            expr: TypedExpr::Column(rizzdb_sql::ColumnBinding {
                scope: scope_id,
                slot: rizzdb_sql::SlotId(slot),
                depth: 0,
                data_type: *dt,
            }),
            data_type: *dt,
        })
        .collect();
    let outer_refs = arm.outer_refs.clone();
    shift_outer(&mut arm, 1);
    BoundSelect {
        input_scope,
        ctes: Vec::new(),
        distinct: false,
        distinct_on: Vec::new(),
        from: Some(BoundFrom::Subquery {
            query: Box::new(arm),
            qualifier: String::new(),
            columns: cols.clone(),
        }),
        joins: Vec::new(),
        filter: None,
        group_by: Vec::new(),
        having: None,
        projections,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        fetch_with_ties: false,
        unions: Vec::new(),
        locking: Vec::new(),
        output_schema: cols,
        outer_refs,
        wildcard: false,
    }
}

/// Shifts outer-column reference depths in `s` by `k` levels.
pub(crate) fn shift_outer(s: &mut BoundSelect, k: u16) {
    if k == 0 {
        return;
    }
    fn shift_expr(e: &mut TypedExpr, min_depth: u16, k: u16) {
        if let TypedExpr::Column(b) = e
            && b.depth >= min_depth
        {
            b.depth += k;
        }
        if let Some(sub) = subquery_mut(e) {
            shift_at(sub, min_depth + 1, k);
        }
        e.for_each_child_mut(|c| shift_expr(c, min_depth, k));
    }
    fn shift_at(s: &mut BoundSelect, min_depth: u16, k: u16) {
        for b in &mut s.outer_refs {
            if b.depth >= min_depth {
                b.depth += k;
            }
        }
        for cte in &mut s.ctes {
            shift_at(&mut cte.query, min_depth + 1, k);
            if let Some(rec) = &mut cte.recursive_term {
                shift_at(rec, min_depth + 1, k);
            }
        }
        if let Some(BoundFrom::Subquery { query, .. }) = &mut s.from {
            shift_at(query, min_depth + 1, k);
        }
        for j in &mut s.joins {
            if let BoundFrom::Subquery { query, .. } = &mut j.right {
                shift_at(query, min_depth + 1, k);
            }
        }
        for u in &mut s.unions {
            shift_at(&mut u.select, min_depth, k);
        }
        for_each_expr_mut(s, &mut |e| shift_expr(e, min_depth, k));
    }
    shift_at(s, 1, k);
}

pub(crate) fn subquery_mut(e: &mut TypedExpr) -> Option<&mut BoundSelect> {
    match e {
        TypedExpr::Exists { subquery, .. }
        | TypedExpr::InSubquery { subquery, .. }
        | TypedExpr::RowInSubquery { subquery, .. }
        | TypedExpr::ScalarSubquery { subquery, .. }
        | TypedExpr::ArraySubquery { subquery, .. } => Some(subquery),
        _ => None,
    }
}

pub(crate) fn subquery_of(e: &TypedExpr) -> Option<&BoundSelect> {
    match e {
        TypedExpr::Exists { subquery, .. }
        | TypedExpr::InSubquery { subquery, .. }
        | TypedExpr::RowInSubquery { subquery, .. }
        | TypedExpr::ScalarSubquery { subquery, .. }
        | TypedExpr::ArraySubquery { subquery, .. } => Some(subquery),
        _ => None,
    }
}

pub(crate) fn for_each_expr(s: &BoundSelect, f: &mut dyn FnMut(&TypedExpr)) {
    if let Some(BoundFrom::TableFunc { args, .. }) = &s.from {
        for a in args {
            f(a);
        }
    }
    for j in &s.joins {
        if let BoundFrom::TableFunc { args, .. } = &j.right {
            for a in args {
                f(a);
            }
        }
        if j.kind != JoinKind::Inner
            && let Some(on) = &j.on
        {
            f(on);
        } else if let Some(on) = &j.on {
            f(on);
        }
    }
    if let Some(fl) = &s.filter {
        f(fl);
    }
    for g in &s.group_by {
        f(g);
    }
    if let Some(h) = &s.having {
        f(h);
    }
    for p in &s.projections {
        f(&p.expr);
    }
    for t in &s.distinct_on {
        if let BoundOrderTarget::Expr(e) = t {
            f(e);
        }
    }
    for o in &s.order_by {
        if let BoundOrderTarget::Expr(e) = &o.target {
            f(e);
        }
    }
    if let Some(l) = &s.limit_expr {
        f(l);
    }
    if let Some(o) = &s.offset_expr {
        f(o);
    }
}

pub(crate) fn for_each_expr_mut(s: &mut BoundSelect, f: &mut dyn FnMut(&mut TypedExpr)) {
    if let Some(BoundFrom::TableFunc { args, .. }) = &mut s.from {
        for a in args {
            f(a);
        }
    }
    for j in &mut s.joins {
        if let BoundFrom::TableFunc { args, .. } = &mut j.right {
            for a in args {
                f(a);
            }
        }
        if let Some(on) = &mut j.on {
            f(on);
        }
    }
    if let Some(fl) = &mut s.filter {
        f(fl);
    }
    for g in &mut s.group_by {
        f(g);
    }
    if let Some(h) = &mut s.having {
        f(h);
    }
    for p in &mut s.projections {
        f(&mut p.expr);
    }
    for t in &mut s.distinct_on {
        if let BoundOrderTarget::Expr(e) = t {
            f(e);
        }
    }
    for o in &mut s.order_by {
        if let BoundOrderTarget::Expr(e) = &mut o.target {
            f(e);
        }
    }
    if let Some(l) = &mut s.limit_expr {
        f(l);
    }
    if let Some(o) = &mut s.offset_expr {
        f(o);
    }
}
