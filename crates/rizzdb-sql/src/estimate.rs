//! A conservative estimate of the heap bytes a parsed statement holds, which callers charge to
//! a query's or a connection's memory budget.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use crate::parser::{
    ConflictAction, CteDef, InsertSource, InsertValue, JoinClause, OrderItem, OrderTarget,
    SelectItem, SelectStmt, SqlExpr, SqlUpdateExpr, Statement, TableRef,
};
use crate::utility::{CreateIndex, CreateTable, Utility};

fn estimate_str_bytes(s: &str) -> usize {
    if s.is_empty() {
        0
    } else {
        s.len().saturating_add(16)
    }
}

fn estimate_parsed_name_bytes(n: &rizzdb_core::ParsedObjectName) -> usize {
    n.schema
        .as_deref()
        .map_or(0, estimate_str_bytes)
        .saturating_add(estimate_str_bytes(&n.name))
}

// recursion-bounded: parsed AST height is bounded by parser Limit::TreeDepth / DepthBudget
fn estimate_expr_bytes(expr: &SqlExpr) -> usize {
    let base = core::mem::size_of::<SqlExpr>();
    let extra = match expr {
        SqlExpr::Column(c) => c
            .table
            .as_deref()
            .map_or(0, estimate_str_bytes)
            .saturating_add(estimate_str_bytes(&c.column)),
        SqlExpr::Literal(v) => rizzdb_core::query_memory::value_bytes(v),
        SqlExpr::Param(_) => 0,
        SqlExpr::Agg {
            arg,
            delim,
            filter,
            order_by,
            ..
        } => arg
            .as_deref()
            .map_or(0, estimate_expr_bytes)
            .saturating_add(delim.as_deref().map_or(0, estimate_expr_bytes))
            .saturating_add(filter.as_deref().map_or(0, estimate_expr_bytes))
            .saturating_add(order_by.as_deref().map_or(0, |obs| {
                obs.iter()
                    .map(|(e, _)| estimate_expr_bytes(e))
                    .fold(0usize, usize::saturating_add)
            })),
        SqlExpr::Window(w) => {
            let mut b = core::mem::size_of::<crate::parser::SqlWindowCall>()
                .saturating_add(estimate_str_bytes(&w.func_name))
                .saturating_add(
                    w.args
                        .iter()
                        .map(estimate_expr_bytes)
                        .fold(0usize, usize::saturating_add),
                )
                .saturating_add(w.filter.as_deref().map_or(0, estimate_expr_bytes));
            match &w.over {
                crate::parser::SqlWindowOver::Named(name) => {
                    b = b.saturating_add(estimate_str_bytes(name));
                }
                crate::parser::SqlWindowOver::Inline(spec) => {
                    b = b.saturating_add(estimate_window_spec_bytes(spec));
                }
            }
            b
        }
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => estimate_expr_bytes(a).saturating_add(estimate_expr_bytes(b)),
        SqlExpr::Like { expr, pattern, .. } => {
            estimate_expr_bytes(expr).saturating_add(estimate_expr_bytes(pattern))
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::IsNotNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. } => estimate_expr_bytes(a),
        SqlExpr::Row(elems) => elems
            .iter()
            .map(estimate_expr_bytes)
            .fold(0usize, usize::saturating_add),
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            let mut b = operand.as_deref().map_or(0, estimate_expr_bytes);
            for (w, t) in branches {
                b = b
                    .saturating_add(estimate_expr_bytes(w))
                    .saturating_add(estimate_expr_bytes(t));
            }
            b.saturating_add(else_expr.as_deref().map_or(0, estimate_expr_bytes))
        }
        SqlExpr::Func { name, args, .. } => estimate_str_bytes(name).saturating_add(
            args.iter()
                .map(estimate_expr_bytes)
                .fold(0usize, usize::saturating_add),
        ),
        SqlExpr::InSubquery { expr, subquery, .. } => {
            estimate_expr_bytes(expr).saturating_add(estimate_select_bytes(subquery))
        }
        SqlExpr::Exists { subquery, .. }
        | SqlExpr::ScalarSubquery(subquery)
        | SqlExpr::ArraySubquery(subquery) => estimate_select_bytes(subquery),
    };
    base.saturating_add(extra)
}

// recursion-bounded: parsed AST height is bounded by parser Limit::TreeDepth / DepthBudget
fn estimate_window_spec_bytes(spec: &crate::parser::SqlWindowSpec) -> usize {
    let mut b = spec
        .base_window
        .as_deref()
        .map_or(0, estimate_str_bytes)
        .saturating_add(
            spec.partition_by
                .iter()
                .map(estimate_expr_bytes)
                .fold(0usize, usize::saturating_add),
        );
    for (e, _) in &spec.order_by {
        b = b.saturating_add(estimate_expr_bytes(e));
    }
    if let Some(frame) = &spec.frame {
        for bound in [&frame.start, &frame.end] {
            match bound {
                crate::parser::SqlWindowFrameBound::Preceding(e)
                | crate::parser::SqlWindowFrameBound::Following(e) => {
                    b = b.saturating_add(estimate_expr_bytes(e));
                }
                crate::parser::SqlWindowFrameBound::UnboundedPreceding
                | crate::parser::SqlWindowFrameBound::CurrentRow
                | crate::parser::SqlWindowFrameBound::UnboundedFollowing => {}
            }
        }
    }
    b
}

// recursion-bounded: parsed AST height is bounded by parser Limit::TreeDepth / DepthBudget
fn estimate_select_item_bytes(item: &SelectItem) -> usize {
    let base = core::mem::size_of::<SelectItem>();
    let extra = match item {
        SelectItem::Wildcard(_) => 0,
        SelectItem::QualifiedWildcard(t, _) => estimate_str_bytes(t),
        SelectItem::Column { col, alias } => col
            .table
            .as_deref()
            .map_or(0, estimate_str_bytes)
            .saturating_add(estimate_str_bytes(&col.column))
            .saturating_add(alias.as_deref().map_or(0, estimate_str_bytes)),
        SelectItem::Agg { col, alias, .. } => col
            .as_ref()
            .map_or(0, |c| {
                c.table
                    .as_deref()
                    .map_or(0, estimate_str_bytes)
                    .saturating_add(estimate_str_bytes(&c.column))
            })
            .saturating_add(alias.as_deref().map_or(0, estimate_str_bytes)),
        SelectItem::Expr { expr, alias } => {
            estimate_expr_bytes(expr).saturating_add(alias.as_deref().map_or(0, estimate_str_bytes))
        }
    };
    base.saturating_add(extra)
}

// recursion-bounded: parsed AST height is bounded by parser Limit::TreeDepth / DepthBudget
fn estimate_table_ref_bytes(tr: &TableRef) -> usize {
    let mut b = core::mem::size_of::<TableRef>()
        .saturating_add(estimate_parsed_name_bytes(&tr.name))
        .saturating_add(tr.alias.as_deref().map_or(0, estimate_str_bytes));
    if let Some(sub) = &tr.subquery {
        b = b.saturating_add(estimate_select_bytes(sub));
    }
    if let Some((fname, args)) = &tr.table_func {
        b = b.saturating_add(estimate_str_bytes(fname));
        for a in args {
            b = b.saturating_add(estimate_expr_bytes(a));
        }
    }
    for col_alias in &tr.column_aliases {
        b = b
            .saturating_add(core::mem::size_of::<String>())
            .saturating_add(estimate_str_bytes(col_alias));
    }
    b
}

// recursion-bounded: parsed AST height is bounded by parser Limit::TreeDepth / DepthBudget
fn estimate_select_bytes(select: &SelectStmt) -> usize {
    let mut b = core::mem::size_of::<SelectStmt>();
    for cte in &select.ctes {
        b = b
            .saturating_add(core::mem::size_of::<CteDef>())
            .saturating_add(estimate_str_bytes(&cte.name))
            .saturating_add(estimate_select_bytes(&cte.query));
        if let Some(cols) = &cte.columns {
            for c in cols {
                b = b
                    .saturating_add(core::mem::size_of::<String>())
                    .saturating_add(estimate_str_bytes(c));
            }
        }
    }
    for d in &select.distinct_on {
        b = b.saturating_add(estimate_expr_bytes(d));
    }
    for item in &select.items {
        b = b.saturating_add(estimate_select_item_bytes(item));
    }
    if let Some(from) = &select.from {
        b = b.saturating_add(estimate_table_ref_bytes(from));
    }
    for jc in &select.joins {
        b = b
            .saturating_add(core::mem::size_of::<JoinClause>())
            .saturating_add(estimate_table_ref_bytes(&jc.table))
            .saturating_add(jc.on.as_ref().map_or(0, estimate_expr_bytes));
        for col in &jc.using {
            b = b
                .saturating_add(core::mem::size_of::<String>())
                .saturating_add(estimate_str_bytes(col));
        }
    }
    if let Some(f) = &select.filter {
        b = b.saturating_add(estimate_expr_bytes(f));
    }
    for g in &select.group_by {
        b = b.saturating_add(estimate_expr_bytes(g));
    }
    if let Some(h) = &select.having {
        b = b.saturating_add(estimate_expr_bytes(h));
    }
    for (name, spec) in &select.windows {
        b = b
            .saturating_add(core::mem::size_of::<(String, crate::parser::SqlWindowSpec)>())
            .saturating_add(estimate_str_bytes(name))
            .saturating_add(estimate_window_spec_bytes(spec));
    }
    for o in &select.order_by {
        b = b.saturating_add(core::mem::size_of::<OrderItem>());
        match &o.target {
            OrderTarget::Col(c) => {
                b = b
                    .saturating_add(c.table.as_deref().map_or(0, estimate_str_bytes))
                    .saturating_add(estimate_str_bytes(&c.column));
            }
            OrderTarget::Agg { col, .. } => {
                if let Some(c) = col {
                    b = b
                        .saturating_add(c.table.as_deref().map_or(0, estimate_str_bytes))
                        .saturating_add(estimate_str_bytes(&c.column));
                }
            }
            OrderTarget::Ordinal(_) => {}
            OrderTarget::Expr(e) => {
                b = b.saturating_add(estimate_expr_bytes(e));
            }
        }
    }
    if let Some(le) = &select.limit_expr {
        b = b.saturating_add(estimate_expr_bytes(le));
    }
    if let Some(oe) = &select.offset_expr {
        b = b.saturating_add(estimate_expr_bytes(oe));
    }
    for (_, _, branch) in &select.unions {
        b = b.saturating_add(estimate_select_bytes(branch));
    }
    for lc in &select.locking {
        b = b.saturating_add(core::mem::size_of::<crate::parser::LockClause>());
        for t in &lc.of_tables {
            b = b
                .saturating_add(core::mem::size_of::<String>())
                .saturating_add(estimate_str_bytes(t));
        }
    }
    b
}

fn estimate_update_expr_bytes(expr: &SqlUpdateExpr) -> usize {
    match expr {
        SqlUpdateExpr::Default => core::mem::size_of::<SqlUpdateExpr>(),
        SqlUpdateExpr::DecimalLiteral(s) => {
            core::mem::size_of::<SqlUpdateExpr>().saturating_add(estimate_str_bytes(s))
        }
        SqlUpdateExpr::Expr(e) => {
            core::mem::size_of::<SqlUpdateExpr>().saturating_add(estimate_expr_bytes(e))
        }
    }
}

pub(crate) fn estimate_stmt_bytes(stmt: &Statement) -> usize {
    match stmt {
        Statement::Select(s) | Statement::Explain { query: s, .. } => estimate_select_bytes(s),
        Statement::Insert {
            table,
            columns,
            overriding: _,
            source,
            on_conflict,
            returning,
        } => {
            let mut bytes = estimate_parsed_name_bytes(table);
            if let Some(cols) = columns {
                for c in cols {
                    bytes = bytes
                        .saturating_add(core::mem::size_of::<String>())
                        .saturating_add(estimate_str_bytes(c));
                }
            }
            match source {
                InsertSource::Values(rows) => {
                    bytes = bytes.saturating_add(
                        rows.len()
                            .saturating_mul(core::mem::size_of::<Vec<InsertValue>>()),
                    );
                    for row in rows {
                        bytes = bytes.saturating_add(
                            row.len()
                                .saturating_mul(core::mem::size_of::<InsertValue>()),
                        );
                        for v in row {
                            match v {
                                InsertValue::DecimalText(s) => {
                                    bytes = bytes.saturating_add(estimate_str_bytes(s));
                                }
                                InsertValue::Expr(e) => {
                                    bytes = bytes.saturating_add(estimate_expr_bytes(e));
                                }
                                InsertValue::Default => {}
                            }
                        }
                    }
                }
                InsertSource::Select(s) => {
                    bytes = bytes.saturating_add(estimate_select_bytes(s));
                }
            }
            if let Some(oc) = on_conflict {
                if let Some(items) = &oc.target_items {
                    for item in items {
                        bytes = bytes.saturating_add(match item {
                            crate::parser::ConflictTargetItem::Column(c) => {
                                core::mem::size_of::<String>().saturating_add(estimate_str_bytes(c))
                            }
                            crate::parser::ConflictTargetItem::Expr(e) => estimate_expr_bytes(e),
                        });
                    }
                }
                if let Some(pred) = &oc.target_predicate {
                    bytes = bytes.saturating_add(estimate_expr_bytes(pred));
                }
                if let ConflictAction::DoUpdate {
                    assignments,
                    filter,
                } = &oc.action
                {
                    for (col, expr) in assignments {
                        bytes = bytes
                            .saturating_add(estimate_str_bytes(col))
                            .saturating_add(estimate_update_expr_bytes(expr));
                    }
                    if let Some(f) = filter {
                        bytes = bytes.saturating_add(estimate_expr_bytes(f));
                    }
                }
            }
            if let Some(ret) = returning {
                for item in ret {
                    bytes = bytes.saturating_add(estimate_select_item_bytes(item));
                }
            }
            bytes
        }
        Statement::Update {
            ctes,
            recursive: _,
            table,
            alias,
            assignments,
            from,
            filter,
            returning,
        } => {
            let mut bytes = estimate_parsed_name_bytes(table);
            if let Some(a) = alias {
                bytes = bytes.saturating_add(estimate_str_bytes(a));
            }
            for cte in ctes {
                bytes = bytes.saturating_add(estimate_str_bytes(&cte.name));
                bytes = bytes.saturating_add(estimate_select_bytes(&cte.query));
            }
            for item in assignments {
                match item {
                    crate::parser::SqlUpdateAssignment::Single(col, expr) => {
                        bytes = bytes
                            .saturating_add(estimate_str_bytes(col))
                            .saturating_add(estimate_update_expr_bytes(expr));
                    }
                    crate::parser::SqlUpdateAssignment::MultiExpr { columns, values } => {
                        for col in columns {
                            bytes = bytes.saturating_add(estimate_str_bytes(col));
                        }
                        for v in values {
                            bytes = bytes.saturating_add(estimate_update_expr_bytes(v));
                        }
                    }
                    crate::parser::SqlUpdateAssignment::MultiSubquery { columns, query } => {
                        for col in columns {
                            bytes = bytes.saturating_add(estimate_str_bytes(col));
                        }
                        bytes = bytes.saturating_add(estimate_select_bytes(query));
                    }
                }
            }
            if let Some((first, joins)) = from {
                bytes = bytes.saturating_add(estimate_table_ref_bytes(first));
                for j in joins {
                    bytes = bytes.saturating_add(estimate_table_ref_bytes(&j.table));
                    if let Some(on) = &j.on {
                        bytes = bytes.saturating_add(estimate_expr_bytes(on));
                    }
                }
            }
            if let Some(f) = filter {
                bytes = bytes.saturating_add(estimate_expr_bytes(f));
            }
            if let Some(ret) = returning {
                for item in ret {
                    bytes = bytes.saturating_add(estimate_select_item_bytes(item));
                }
            }
            bytes
        }
        Statement::Delete {
            ctes,
            recursive: _,
            table,
            alias,
            using,
            filter,
            returning,
        } => {
            let mut bytes = estimate_parsed_name_bytes(table);
            if let Some(a) = alias {
                bytes = bytes.saturating_add(estimate_str_bytes(a));
            }
            for cte in ctes {
                bytes = bytes.saturating_add(estimate_str_bytes(&cte.name));
                bytes = bytes.saturating_add(estimate_select_bytes(&cte.query));
            }
            if let Some((first, joins)) = using {
                bytes = bytes.saturating_add(estimate_table_ref_bytes(first));
                for j in joins {
                    bytes = bytes.saturating_add(estimate_table_ref_bytes(&j.table));
                    if let Some(on) = &j.on {
                        bytes = bytes.saturating_add(estimate_expr_bytes(on));
                    }
                }
            }
            if let Some(f) = filter {
                bytes = bytes.saturating_add(estimate_expr_bytes(f));
            }
            if let Some(ret) = returning {
                for item in ret {
                    bytes = bytes.saturating_add(estimate_select_item_bytes(item));
                }
            }
            bytes
        }
        Statement::Utility(Utility::CreateTable(CreateTable {
            name,
            columns,
            primary_key,
            default_exprs,
            checks,
            unique_constraints,
            foreign_keys,
            type_bounds,
            ..
        })) => estimate_parsed_name_bytes(name)
            .saturating_add(
                columns
                    .len()
                    .saturating_mul(core::mem::size_of::<rizzdb_core::ColumnDef>() + 32),
            )
            .saturating_add(primary_key.len().saturating_mul(40))
            .saturating_add(
                default_exprs
                    .iter()
                    .map(|(c, e)| estimate_str_bytes(c).saturating_add(estimate_str_bytes(e)))
                    .fold(0usize, usize::saturating_add),
            )
            .saturating_add(
                checks
                    .iter()
                    .map(|c| {
                        c.name
                            .as_deref()
                            .map_or(0, estimate_str_bytes)
                            .saturating_add(estimate_str_bytes(&c.expr_sql))
                            .saturating_add(64)
                    })
                    .fold(0usize, usize::saturating_add),
            )
            .saturating_add(unique_constraints.len().saturating_mul(96))
            .saturating_add(foreign_keys.len().saturating_mul(128))
            .saturating_add(type_bounds.len().saturating_mul(64)),
        Statement::Utility(Utility::CreateIndex(CreateIndex {
            name,
            table,
            keys,
            bands,
            predicate,
            ..
        })) => estimate_str_bytes(name)
            .saturating_add(estimate_parsed_name_bytes(table))
            .saturating_add(
                keys.iter()
                    .map(|k| match k {
                        crate::utility::ParsedIndexKey::Column(s)
                        | crate::utility::ParsedIndexKey::Expr(s) => {
                            40usize.saturating_add(estimate_str_bytes(s))
                        }
                    })
                    .fold(0usize, usize::saturating_add),
            )
            .saturating_add(predicate.as_deref().map_or(0, estimate_str_bytes))
            .saturating_add(
                bands
                    .iter()
                    .flatten()
                    .flat_map(|v| v.iter())
                    .map(rizzdb_core::query_memory::value_bytes)
                    .fold(0usize, usize::saturating_add),
            ),
        Statement::Utility(Utility::DropIndex { name, .. } | Utility::DropTable { name, .. }) => {
            estimate_parsed_name_bytes(name)
        }
        Statement::Savepoint { name }
        | Statement::ReleaseSavepoint { name }
        | Statement::RollbackToSavepoint { name } => estimate_str_bytes(name),
        Statement::Utility(Utility::CreateView(cv)) => estimate_parsed_name_bytes(&cv.name)
            .saturating_add(estimate_str_bytes(&cv.query_sql))
            .saturating_add(
                cv.columns
                    .as_ref()
                    .map_or(0, |cols| cols.iter().map(|c| estimate_str_bytes(c)).sum()),
            ),
        Statement::Utility(Utility::DropView { names, .. })
        | Statement::Utility(Utility::DropSequence { names, .. })
        | Statement::Utility(Utility::DropType { names, .. }) => names
            .iter()
            .map(estimate_parsed_name_bytes)
            .fold(0usize, usize::saturating_add),
        Statement::Utility(Utility::DropSchema { names, .. }) => names
            .iter()
            .map(|n| estimate_str_bytes(n))
            .fold(0usize, usize::saturating_add),
        Statement::Utility(Utility::CreateTypeEnum { name, labels }) => {
            estimate_parsed_name_bytes(name)
                .saturating_add(
                    labels
                        .iter()
                        .map(|l| estimate_str_bytes(l))
                        .fold(0usize, usize::saturating_add),
                )
                .saturating_add(64)
        }
        Statement::Utility(Utility::AlterType { name, .. }) => {
            estimate_parsed_name_bytes(name).saturating_add(128)
        }
        Statement::Utility(Utility::CreateSchema { name, .. }) => estimate_str_bytes(name),
        Statement::Utility(Utility::CreateSequence(cs)) => {
            estimate_parsed_name_bytes(&cs.name).saturating_add(128)
        }
        Statement::Utility(Utility::AlterSequence(al)) => {
            estimate_parsed_name_bytes(&al.name).saturating_add(128)
        }
        Statement::Utility(Utility::CreateTableAs(ctas)) => estimate_parsed_name_bytes(&ctas.name)
            .saturating_add(estimate_str_bytes(&ctas.query_sql))
            .saturating_add(
                ctas.columns
                    .iter()
                    .map(|c| estimate_str_bytes(c))
                    .fold(0usize, usize::saturating_add),
            ),
        Statement::Utility(Utility::AlterTable { table, ops, .. }) => {
            estimate_parsed_name_bytes(table)
                .saturating_add(ops.len().saturating_mul(128))
                .saturating_add(64)
        }
        Statement::Utility(Utility::Truncate { tables, .. }) => tables
            .iter()
            .map(estimate_parsed_name_bytes)
            .fold(128usize, usize::saturating_add),
        Statement::Utility(Utility::CompactTable { table }) => {
            estimate_parsed_name_bytes(table).saturating_add(128)
        }
        Statement::Utility(Utility::CommentOn { target, comment }) => {
            let target_bytes = match target {
                crate::utility::CommentObject::Table(n)
                | crate::utility::CommentObject::Index(n)
                | crate::utility::CommentObject::View(n)
                | crate::utility::CommentObject::Type(n) => estimate_parsed_name_bytes(n),
                crate::utility::CommentObject::Schema(s) => estimate_str_bytes(s),
                crate::utility::CommentObject::Column { relation, column } => {
                    estimate_parsed_name_bytes(relation).saturating_add(estimate_str_bytes(column))
                }
                crate::utility::CommentObject::Constraint { table, name } => {
                    estimate_parsed_name_bytes(table).saturating_add(estimate_str_bytes(name))
                }
            };
            target_bytes
                .saturating_add(comment.as_deref().map_or(0, estimate_str_bytes))
                .saturating_add(64)
        }
        Statement::Utility(Utility::Analyze { targets }) => targets
            .iter()
            .map(|(t, cols)| {
                estimate_parsed_name_bytes(t).saturating_add(
                    cols.iter()
                        .map(|c| estimate_str_bytes(c))
                        .fold(0usize, usize::saturating_add),
                )
            })
            .fold(64usize, usize::saturating_add),
        Statement::Utility(Utility::Checkpoint)
        | Statement::Begin { .. }
        | Statement::Commit
        | Statement::Rollback => 0,
    }
}
