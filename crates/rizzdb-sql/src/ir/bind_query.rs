//! `SELECT`, `WITH` CTE, `FROM`/`JOIN`, `GROUP BY`, `HAVING`, and `ORDER BY` binding.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use super::*;

impl<'a, C: CatalogLookup> SqlBinder<'a, C> {
    /// Binds a [`SelectStmt`] into a typed [`BoundSelect`], also inferring any positional parameter
    /// types in `params`.
    pub(crate) fn bind_select(
        &mut self,
        select: &SelectStmt,
        params: &mut [Option<DataType>],
    ) -> Result<BoundSelect> {
        self.bind_select_boxed(select, params).map(|b| *b)
    }

    /// Registers outer `WITH` CTE schemas on this binder so DML `SET` / `RETURNING` subqueries
    /// can reference top-level CTEs.
    pub(crate) fn install_outer_ctes(&mut self, ctes: &[BoundCte]) {
        for cte in ctes {
            self.cte_schemas.insert(
                cte.name.clone(),
                alloc::sync::Arc::from(cte.query.output_schema.as_slice()),
            );
        }
    }

    /// Binds a sub-SELECT (`SET (c1, c2) = (SELECT ...)`) with `scope` active as the immediate
    /// outer scope (`depth == 1`).
    pub(crate) fn bind_subselect_lent(
        &mut self,
        select: &SelectStmt,
        scope: &mut BindScope,
        params: &mut [Option<DataType>],
    ) -> Result<BoundSelect> {
        let id = scope.scope_id;
        self.next_scope_id = self.next_scope_id.max(id.0.wrapping_add(1));
        self.scope_stack
            .push(core::mem::replace(scope, BindScope::new(id)));
        self.outer_ref_stack.push(Vec::new());
        let res = self.bind_select(select, params);
        let _ = self.outer_ref_stack.pop();
        *scope = self.scope_stack.pop().expect("the lent scope is on top");
        res
    }

    #[inline(never)]
    pub(super) fn bind_select_boxed(
        &mut self,
        select: &SelectStmt,
        params: &mut [Option<DataType>],
    ) -> Result<Box<BoundSelect>> {
        self.with_depth(|b| b.bind_select_boxed_step(select, params))
    }

    fn bind_select_boxed_step(
        &mut self,
        select: &SelectStmt,
        params: &mut [Option<DataType>],
    ) -> Result<Box<BoundSelect>> {
        self.check_bind_budget()?;
        let saved_ctes = self.cte_schemas.clone();
        let saved_in_window = core::mem::replace(&mut self.in_window, false);
        let scope_id = self.alloc_scope_id();

        // Push this query's scope (initially empty so CTEs, FROM table functions, and derived
        // tables cannot see peer FROM tables yet while outer refs resolve at `depth >= 1`) and
        // its outer-ref collector before binding CTEs/FROM/JOINs.
        self.scope_stack.push(BindScope::new(scope_id));
        self.outer_ref_stack.push(Vec::new());

        let result = self.bind_select_body(select, params, scope_id);

        let my_outer_refs = self.outer_ref_stack.pop().unwrap_or_default();
        self.scope_stack.pop();
        self.in_window = saved_in_window;
        self.cte_schemas = saved_ctes;

        // Propagate any outer refs targeting grandparents (`depth > 1`) up to the enclosing query.
        if let Some(parent_outer) = self.outer_ref_stack.last_mut() {
            for b in my_outer_refs {
                if b.depth > 1 {
                    let lifted = ColumnBinding {
                        depth: b.depth - 1,
                        ..b
                    };
                    if !parent_outer.contains(&lifted) {
                        parent_outer.push(lifted);
                    }
                }
            }
        }

        result.map(|b| Box::new(crate::coercion::TypeCoercer::coerce_select_local(*b)))
    }

    #[inline(never)]
    pub(super) fn bind_select_body(
        &mut self,
        select: &SelectStmt,
        params: &mut [Option<DataType>],
        scope_id: ScopeId,
    ) -> Result<Box<BoundSelect>> {
        let bound_ctes = if select.ctes.is_empty() {
            Vec::new()
        } else {
            self.bind_select_ctes(select, params)?
        };
        let mut scope = BindScope::new(scope_id);

        // Bind FROM relation (with empty inner scope on top of stack).
        let mut seen_quals: Vec<String> = Vec::new();
        let bound_from = match &select.from {
            Some(tr) => {
                let allow_lateral = tr.lateral || tr.table_func.is_some();
                let prev_dml_lat = self.in_dml_lateral;
                self.in_dml_lateral = if self.scope_stack.len() == 1 {
                    self.dml_target_qualifier.is_some() && allow_lateral
                } else {
                    prev_dml_lat && allow_lateral
                };
                let bound = self.bind_table_ref(tr, params);
                self.in_dml_lateral = prev_dml_lat;
                let bound = bound?;
                seen_quals.push(bound.qualifier.clone());
                let slots = scope.push_item(Some(bound.qualifier), bound.cols)?;
                if let Some(schema) = &bound.schema {
                    scope.stamp_schema(slots.clone(), schema);
                }
                if let BoundFrom::Table { table_id, def, .. } = &bound.from {
                    scope.stamp_origins(slots, *table_id, def);
                }
                Some(bound.from)
            }
            None => None,
        };

        // Bind JOINs incrementally so each ON predicate sees the left+right tables joined so
        // far; LATERAL subqueries and table functions (implicitly lateral) see left siblings.
        let mut bound_joins = Vec::with_capacity(select.joins.len());
        for join in &select.joins {
            let allow_lateral = join.table.lateral || join.table.table_func.is_some();
            if let Some(top) = self.scope_stack.last_mut() {
                *top = if allow_lateral {
                    scope.clone()
                } else {
                    BindScope::new(scope_id)
                };
            }
            let prev_dml_lat = self.in_dml_lateral;
            self.in_dml_lateral = if self.scope_stack.len() == 1 {
                self.dml_target_qualifier.is_some() && allow_lateral
            } else {
                prev_dml_lat && allow_lateral
            };
            let bound = self.bind_table_ref(&join.table, params);
            self.in_dml_lateral = prev_dml_lat;
            let bound = bound?;
            let lateral = allow_lateral && super::select::from_has_lateral_ref(&bound.from);
            if lateral {
                if !matches!(join.kind, JoinKind::Inner | JoinKind::Left) {
                    return Err(Error::query_error(
                        rizzdb_core::QueryErrorKind::InvalidColumnReference,
                        "invalid reference to FROM-clause entry: the combining JOIN type must be INNER or LEFT for a LATERAL reference",
                    ));
                }
                if let BoundFrom::Subquery { query, .. } = &bound.from {
                    super::select::check_lateral_outer_aggregates(query)?;
                }
            }
            if !matches!(join.kind, JoinKind::Semi | JoinKind::Anti) {
                if self.mode == BindMode::Strict && seen_quals.contains(&bound.qualifier) {
                    return Err(Error::query_error(
                        rizzdb_core::QueryErrorKind::DuplicateAlias,
                        format!("table name {:?} specified more than once", bound.qualifier),
                    ));
                }
                seen_quals.push(bound.qualifier.clone());
            }
            let joined =
                scope.push_join(Some(bound.qualifier), bound.cols, join.natural, &join.using)?;
            if let Some(schema) = &bound.schema {
                scope.stamp_schema(joined.slots.clone(), schema);
            }
            if let BoundFrom::Table { table_id, def, .. } = &bound.from {
                scope.stamp_origins(joined.slots.clone(), *table_id, def);
            }
            if !joined.natural_pairs.is_empty() && self.capturing_view() {
                let nat_origins: Vec<(TableId, ColumnId)> = joined
                    .natural_pairs
                    .iter()
                    .flat_map(|&(l, r)| {
                        scope.entries[l].origins().chain(scope.entries[r].origins())
                    })
                    .collect();
                self.record_origins(nat_origins);
            }
            let bound_on = match &join.on {
                Some(on_expr) => {
                    if let Some(top) = self.scope_stack.last_mut() {
                        *top = scope.clone();
                    }
                    let b = self.bind_condition(on_expr, "JOIN ON", params)?;
                    if self.mode == BindMode::Strict && contains_window(&b) {
                        return Err(invalid("window functions are not allowed in JOIN ON"));
                    }
                    Some(b)
                }
                None => None,
            };
            scope.close_join(join.kind, &joined);
            bound_joins.push(BoundJoin {
                kind: join.kind,
                natural: join.natural,
                using: join.using.clone(),
                right: bound.from,
                on: bound_on,
                lateral,
            });
        }

        // The scope moves onto the stack while the clauses bind and is taken back after.
        if let Some(top) = self.scope_stack.last_mut() {
            *top = scope;
        }
        self.bind_select_after_from(
            select,
            params,
            scope_id,
            bound_ctes,
            bound_from,
            bound_joins,
        )
    }

    #[inline(never)]
    pub(super) fn bind_select_ctes(
        &mut self,
        select: &SelectStmt,
        params: &mut [Option<DataType>],
    ) -> Result<Vec<BoundCte>> {
        let mut bound_ctes = Vec::with_capacity(select.ctes.len());
        let mut seen_cte_names = rizzdb_core::FxSet::with_capacity(select.ctes.len());
        for cte in &select.ctes {
            if !seen_cte_names.insert(cte.name.clone()) {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::DuplicateAlias,
                    message: format!("WITH query name \"{}\" specified more than once", cte.name),
                });
            }
            if select.recursive && select_references_table(&cte.query, &cte.name) {
                let Some(rec_idx) = cte
                    .query
                    .unions
                    .iter()
                    .position(|(_, _, b)| select_references_table(b, &cte.name))
                else {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: format!(
                            "recursive query \"{}\" does not have the form non-recursive-term UNION [ALL] recursive-term",
                            cte.name
                        ),
                    });
                };
                let (rec_op, union_all, _) = &cte.query.unions[rec_idx];
                if *rec_op != SetOp::Union {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: format!(
                            "recursive query \"{}\" does not have the form non-recursive-term UNION [ALL] recursive-term",
                            cte.name
                        ),
                    });
                }
                if !cte.query.order_by.is_empty() {
                    return Err(Error::Unsupported {
                        message: "ORDER BY in a recursive query is not implemented".into(),
                    });
                }
                if cte.query.offset.is_some() || cte.query.offset_expr.is_some() {
                    return Err(Error::Unsupported {
                        message: "OFFSET in a recursive query is not implemented".into(),
                    });
                }
                if cte.query.limit.is_some() || cte.query.limit_expr.is_some() {
                    return Err(Error::Unsupported {
                        message: "LIMIT in a recursive query is not implemented".into(),
                    });
                }
                if !cte.query.locking.is_empty() {
                    return Err(Error::Unsupported {
                        message: "FOR UPDATE/SHARE in a recursive query is not implemented".into(),
                    });
                }
                let mut anchor = cte.query.clone();
                let mut tail = anchor.unions.split_off(rec_idx);
                if select_references_table(&anchor, &cte.name) {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: format!(
                            "recursive reference to query \"{}\" must not appear within its non-recursive term",
                            cte.name
                        ),
                    });
                }
                let (_, _, mut rec_step) = tail.remove(0);
                if !tail.is_empty() {
                    if tail.iter().any(|(op, _, _)| *op != SetOp::Union) {
                        return Err(Error::InvalidQuery {
                            kind: rizzdb_core::QueryErrorKind::Syntax,
                            message: format!(
                                "recursive query \"{}\" does not have the form non-recursive-term UNION [ALL] recursive-term",
                                cte.name
                            ),
                        });
                    }
                    rec_step.unions.extend(tail);
                }
                let mut bound_anchor = self.bind_select(&anchor, params)?;
                let mut cols = bound_anchor.output_schema.clone();
                if let Some(rename) = &cte.columns {
                    check_alias_count(&cte.name, cols.len(), rename.len())?;
                    for (dst, new_name) in cols.iter_mut().zip(rename.iter()) {
                        dst.0 = new_name.clone();
                    }
                }
                self.cte_schemas
                    .insert(cte.name.clone(), alloc::sync::Arc::from(cols.clone()));
                let mut bound_step = self.bind_select(&rec_step, params)?;
                if bound_step.output_schema.len() != cols.len() {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: "each UNION query must have the same number of columns".into(),
                    });
                }
                let mut widened = false;
                for (col_idx, (_, col_dt)) in cols.iter_mut().enumerate() {
                    let a_dt = bound_select_typed_col_type(&bound_anchor, col_idx);
                    let r_dt = bound_select_typed_col_type(&bound_step, col_idx);
                    let common = match (a_dt, r_dt) {
                        (Some(a), Some(r)) => {
                            Some(a.common_type(r).ok_or_else(|| Error::InvalidQuery {
                                kind: rizzdb_core::QueryErrorKind::DatatypeMismatch,
                                message: format!(
                                    "recursive query \"{}\" column {} types {a:?} and {r:?} cannot be matched",
                                    cte.name,
                                    col_idx + 1
                                ),
                            })?)
                        }
                        (Some(a), None) => Some(a),
                        (None, Some(r)) => Some(r),
                        (None, None) => None,
                    };
                    if let Some(common) = common {
                        if *col_dt != common {
                            *col_dt = common;
                            widened = true;
                        }
                        propagate_union_col_type(
                            &mut bound_anchor,
                            col_idx,
                            common,
                            params,
                            self.catalog,
                        )?;
                        propagate_union_col_type(
                            &mut bound_step,
                            col_idx,
                            common,
                            params,
                            self.catalog,
                        )?;
                    }
                }
                if widened {
                    self.cte_schemas
                        .insert(cte.name.clone(), alloc::sync::Arc::from(cols.clone()));
                    bound_step = self.bind_select(&rec_step, params)?;
                    for (col_idx, (_, col_dt)) in cols.iter_mut().enumerate() {
                        propagate_union_col_type(
                            &mut bound_step,
                            col_idx,
                            *col_dt,
                            params,
                            self.catalog,
                        )?;
                    }
                }
                bound_anchor.output_schema = cols.clone();
                bound_step.output_schema = cols;
                bound_ctes.push(BoundCte {
                    name: cte.name.clone(),
                    recursive: true,
                    union_all: *union_all,
                    materialized: cte.materialized,
                    query: bound_anchor,
                    recursive_term: Some(bound_step),
                });
            } else {
                let bound_cte = self.bind_select(&cte.query, params)?;
                let mut cols = bound_cte.output_schema.clone();
                if let Some(rename) = &cte.columns {
                    check_alias_count(&cte.name, cols.len(), rename.len())?;
                    for (dst, new_name) in cols.iter_mut().zip(rename.iter()) {
                        dst.0 = new_name.clone();
                    }
                }
                self.cte_schemas
                    .insert(cte.name.clone(), alloc::sync::Arc::from(cols));
                bound_ctes.push(BoundCte {
                    name: cte.name.clone(),
                    recursive: false,
                    union_all: false,
                    materialized: cte.materialized,
                    query: bound_cte,
                    recursive_term: None,
                });
            }
        }
        Ok(bound_ctes)
    }

    #[inline(never)]
    pub(super) fn bind_select_after_from(
        &mut self,
        select: &SelectStmt,
        params: &mut [Option<DataType>],
        scope_id: ScopeId,
        bound_ctes: Vec<BoundCte>,
        bound_from: Option<BoundFrom>,
        bound_joins: Vec<BoundJoin>,
    ) -> Result<Box<BoundSelect>> {
        let check_col_limit = |count: usize| -> Result<()> {
            crate::Limit::Columns.check(count, || "query".into())?;
            Ok(())
        };
        let filter = select
            .filter
            .as_ref()
            .map(|f| self.bind_condition(f, "WHERE", params))
            .transpose()?;
        if self.mode == BindMode::Strict && filter.as_ref().is_some_and(contains_window) {
            return Err(invalid("window functions are not allowed in WHERE"));
        }
        let group_by_sql = match self.scope_stack.last() {
            Some(top) => crate::grouping::expand_group_by_aliases(select, top)?,
            None => select.group_by.clone(),
        };
        let group_by: Vec<TypedExpr> = group_by_sql
            .iter()
            .map(|g| self.bind_expr_inner(g, params))
            .collect::<Result<_>>()?;
        if self.mode == BindMode::Strict && group_by.iter().any(contains_window) {
            return Err(invalid("window functions are not allowed in GROUP BY"));
        }
        let having = select
            .having
            .as_ref()
            .map(|h| {
                let h = crate::grouping::resolve_having_aliases(
                    h,
                    select,
                    &group_by_sql,
                    self.scope_stack.last(),
                );
                self.bind_condition(&h, "HAVING", params)
            })
            .transpose()?;
        if self.mode == BindMode::Strict && having.as_ref().is_some_and(contains_window) {
            return Err(invalid("window functions are not allowed in HAVING"));
        }

        if select.from.is_none()
            && self.mode == BindMode::Strict
            && crate::grouping::select_is_aggregate(select)
        {
            return Err(invalid("aggregates and GROUP BY require a FROM clause"));
        }

        // Register named WINDOW clauses for this SELECT (restored unconditionally below).
        let saved_windows = if select.windows.is_empty() && self.window_defs.is_empty() {
            None
        } else {
            let prev = core::mem::take(&mut self.window_defs);
            for (wname, wspec) in &select.windows {
                if self.window_defs.contains_key(wname) {
                    self.window_defs = prev;
                    return Err(invalid(format!("window {wname:?} is already defined")));
                }
                self.window_defs.insert(wname.clone(), wspec.clone());
            }
            Some(prev)
        };
        // Bind SELECT projections (expanding `*` and `table.*`).
        let mut projections = Vec::new();
        for item in &select.items {
            match item {
                SelectItem::Wildcard(span) => {
                    if select.from.is_none() && self.mode == BindMode::Strict {
                        if let Some(prev) = saved_windows {
                            self.window_defs = prev;
                        }
                        return Err(invalid("SELECT * with no tables specified is not valid"));
                    }
                    let capture = self.capturing_view();
                    let mut star_origins = Vec::new();
                    let mut star_sql = Vec::new();
                    let mut star_expandable = span.is_some();
                    {
                        let Some(scope) = self.scope_stack.last() else {
                            continue;
                        };
                        for entry in scope.star() {
                            if let Err(e) = check_col_limit(projections.len().saturating_add(1)) {
                                if let Some(prev) = saved_windows {
                                    self.window_defs = prev;
                                }
                                return Err(e);
                            }
                            if capture {
                                star_origins.extend(entry.origins());
                                if star_expandable {
                                    if let Some(rendered) = format_expanded_entry(scope, entry) {
                                        star_sql.push(rendered);
                                    } else {
                                        star_expandable = false;
                                    }
                                }
                            }
                            let expr = entry.to_expr(0);
                            let data_type =
                                expr.describe_data_type().unwrap_or(entry.binding.data_type);
                            projections.push(BoundProjection {
                                name: entry.name.clone(),
                                expr,
                                data_type,
                            });
                        }
                    }
                    if !star_origins.is_empty() {
                        self.record_origins(star_origins);
                    }
                    if star_expandable && !star_sql.is_empty() {
                        self.record_star_expansion(*span, star_sql.join(", "));
                    }
                }
                SelectItem::QualifiedWildcard(qual, span) => {
                    let mut matched = false;
                    let capture = self.capturing_view();
                    let mut star_origins = Vec::new();
                    let mut star_sql = Vec::new();
                    let mut star_expandable = span.is_some();
                    {
                        let Some(scope) = self.scope_stack.last() else {
                            continue;
                        };
                        for entry in scope.qualified_star(qual) {
                            matched = true;
                            if let Err(e) = check_col_limit(projections.len().saturating_add(1)) {
                                if let Some(prev) = saved_windows {
                                    self.window_defs = prev;
                                }
                                return Err(e);
                            }
                            if capture {
                                star_origins.extend(entry.origins());
                                if star_expandable {
                                    if entry_ref_is_unambiguous(scope, entry) {
                                        star_sql.push(format_qualified_entry(entry));
                                    } else {
                                        star_expandable = false;
                                    }
                                }
                            }
                            projections.push(BoundProjection {
                                name: entry.name.clone(),
                                expr: TypedExpr::Column(entry.binding),
                                data_type: entry.binding.data_type,
                            });
                        }
                    }
                    if !matched && self.mode == BindMode::Strict {
                        if let Some(prev) = saved_windows {
                            self.window_defs = prev;
                        }
                        return Err(Error::UnknownTableName { name: qual.clone() });
                    }
                    if !star_origins.is_empty() {
                        self.record_origins(star_origins);
                    }
                    if star_expandable && !star_sql.is_empty() {
                        self.record_star_expansion(*span, star_sql.join(", "));
                    }
                }
                SelectItem::Column { col, alias } => {
                    if let Err(e) = check_col_limit(projections.len().saturating_add(1)) {
                        if let Some(prev) = saved_windows {
                            self.window_defs = prev;
                        }
                        return Err(e);
                    }
                    let expr = match self.bind_expr_inner(&SqlExpr::Column(col.clone()), params) {
                        Ok(e) => e,
                        Err(e) => {
                            if let Some(prev) = saved_windows {
                                self.window_defs = prev;
                            }
                            return Err(e);
                        }
                    };
                    let dt = expr.describe_data_type().unwrap_or(DataType::Int64);
                    let name = alias.clone().unwrap_or_else(|| col.column.clone());
                    projections.push(BoundProjection {
                        name,
                        expr,
                        data_type: dt,
                    });
                }
                SelectItem::Agg { func, col, alias } => {
                    if let Err(e) = check_col_limit(projections.len().saturating_add(1)) {
                        if let Some(prev) = saved_windows {
                            self.window_defs = prev;
                        }
                        return Err(e);
                    }
                    let mut arg_expr = match col
                        .as_ref()
                        .map(|c| self.bind_expr_inner(&SqlExpr::Column(c.clone()), params))
                        .transpose()
                    {
                        Ok(e) => e,
                        Err(e) => {
                            if let Some(prev) = saved_windows {
                                self.window_defs = prev;
                            }
                            return Err(e);
                        }
                    };
                    if let Err(e) = self.validate_agg_operand(*func, arg_expr.as_mut(), params) {
                        if let Some(prev) = saved_windows {
                            self.window_defs = prev;
                        }
                        return Err(e);
                    }
                    let out_ty = agg_output_type(
                        *func,
                        arg_expr.as_ref().and_then(TypedExpr::describe_data_type),
                    );
                    let name = alias.clone().unwrap_or_else(|| func.name().to_owned());
                    projections.push(BoundProjection {
                        name,
                        expr: TypedExpr::Agg {
                            func: *func,
                            arg: arg_expr.map(Box::new),
                            delim: None,
                            filter: None,
                            order_by: None,
                            ty: out_ty,
                        },
                        data_type: out_ty,
                    });
                }
                SelectItem::Expr { expr, alias } => {
                    if let Err(e) = check_col_limit(projections.len().saturating_add(1)) {
                        if let Some(prev) = saved_windows {
                            self.window_defs = prev;
                        }
                        return Err(e);
                    }
                    let bound_expr = match self.bind_expr_inner(expr, params) {
                        Ok(e) => e,
                        Err(e) => {
                            if let Some(prev) = saved_windows {
                                self.window_defs = prev;
                            }
                            return Err(e);
                        }
                    };
                    // PostgreSQL resolves all-unknown / all-NULL projection expressions
                    // (e.g. `COALESCE(NULL, NULL)`, `GREATEST(NULL, NULL)`, `SELECT NULL`)
                    // to `TEXT` (OID 25), not `INT8` (OID 20).
                    let dt = bound_expr.describe_data_type().unwrap_or(DataType::Text);
                    let name = alias
                        .clone()
                        .unwrap_or_else(|| figure_col_name(expr, Some(&bound_expr)));
                    projections.push(BoundProjection {
                        name,
                        expr: bound_expr,
                        data_type: dt,
                    });
                }
            }
        }

        // Bind non-set-op ORDER BY against projections + FROM scope; set-operation ORDER BY is
        // bound after `unions` strictly against the unified `output_schema`.
        let mut order_by = Vec::with_capacity(select.order_by.len());
        if select.unions.is_empty() {
            let bind_order_res: Result<()> = (|| {
                for OrderItem { target, order } in &select.order_by {
                    let bound_target = match target {
                        OrderTarget::Ordinal(ord) => {
                            if *ord == 0 || *ord > projections.len() {
                                if self.mode == BindMode::Strict {
                                    return Err(Error::query_error(
                                        rizzdb_core::QueryErrorKind::InvalidColumnReference,
                                        format!(
                                            "ORDER BY position {ord} is out of range (1..={})",
                                            projections.len()
                                        ),
                                    ));
                                }
                                BoundOrderTarget::OutputSlot(SlotId(0))
                            } else {
                                BoundOrderTarget::OutputSlot(SlotId(*ord - 1))
                            }
                        }
                        OrderTarget::Col(col) => {
                            let alias_hits =
                                order_output_hits(col, projections.iter().map(|p| p.name.as_str()));
                            if let [pos, rest @ ..] = alias_hits.as_slice() {
                                if self.mode == BindMode::Strict
                                    && rest
                                        .iter()
                                        .any(|&i| projections[i].expr != projections[*pos].expr)
                                {
                                    return Err(Error::query_error(
                                        rizzdb_core::QueryErrorKind::AmbiguousColumn,
                                        format!("ambiguous ORDER BY column {:?}", col.column),
                                    ));
                                }
                                order_by.push(BoundOrderItem {
                                    target: BoundOrderTarget::OutputSlot(SlotId(*pos)),
                                    order: *order,
                                });
                                continue;
                            }
                            match self.resolve_col_expr(col) {
                                Ok(Some(e)) => BoundOrderTarget::Expr(e),
                                Ok(None)
                                | Err(
                                    Error::UnknownColumnName { .. }
                                    | Error::InvalidQuery {
                                        kind: rizzdb_core::QueryErrorKind::UndefinedTable,
                                        ..
                                    },
                                ) if let Some(call) = self.json_dot_path(col)? => {
                                    BoundOrderTarget::Expr(self.bind_expr_inner(&call, params)?)
                                }
                                Ok(None)
                                | Err(
                                    Error::UnknownColumnName { .. }
                                    | Error::InvalidQuery {
                                        kind: rizzdb_core::QueryErrorKind::UndefinedTable,
                                        ..
                                    },
                                ) => {
                                    if self.mode == BindMode::Permissive {
                                        BoundOrderTarget::Expr(TypedExpr::UnresolvedColumn(
                                            col.clone(),
                                        ))
                                    } else {
                                        return Err(self.unresolved_col_err(col));
                                    }
                                }
                                Err(e) => return Err(e),
                            }
                        }
                        OrderTarget::Agg { func, col } => {
                            let mut arg_expr = col
                                .as_ref()
                                .map(|c| self.bind_expr_inner(&SqlExpr::Column(c.clone()), params))
                                .transpose()?;
                            self.validate_agg_operand(*func, arg_expr.as_mut(), params)?;
                            let out_ty = agg_output_type(
                                *func,
                                arg_expr.as_ref().and_then(TypedExpr::describe_data_type),
                            );
                            BoundOrderTarget::Expr(TypedExpr::Agg {
                                func: *func,
                                arg: arg_expr.map(Box::new),
                                delim: None,
                                filter: None,
                                order_by: None,
                                ty: out_ty,
                            })
                        }
                        OrderTarget::Expr(e) => {
                            BoundOrderTarget::Expr(self.bind_expr_inner(e, params)?)
                        }
                    };
                    order_by.push(BoundOrderItem {
                        target: bound_target,
                        order: *order,
                    });
                }
                Ok(())
            })();
            if let Some(prev) = saved_windows {
                self.window_defs = prev;
            }
            bind_order_res?;
        } else if let Some(prev) = saved_windows {
            self.window_defs = prev;
        }

        if select.unions.is_empty() && self.mode == BindMode::Strict {
            for item in &order_by {
                let dt = match &item.target {
                    BoundOrderTarget::OutputSlot(s) => projections.get(s.0).map(|p| p.data_type),
                    BoundOrderTarget::Expr(e) => e.describe_data_type(),
                };
                if dt.is_some_and(|dt| !dt.is_orderable()) {
                    return Err(invalid("ORDER BY on Json"));
                }
            }
        }
        // PostgreSQL rule (`42P10`): under `SELECT DISTINCT`, each sort key is an output.
        if select.unions.is_empty() && select.distinct && self.mode == BindMode::Strict {
            for item in &order_by {
                if let BoundOrderTarget::Expr(e) = &item.target
                    && !matches!(e, TypedExpr::Literal(..))
                    && !projections.iter().any(|p| p.expr == *e)
                {
                    return Err(Error::query_error(
                        rizzdb_core::QueryErrorKind::InvalidColumnReference,
                        "for SELECT DISTINCT, ORDER BY expressions must appear in select list",
                    ));
                }
            }
        }

        let mut bind_count = |e: &Option<Box<SqlExpr>>| -> Result<Option<TypedExpr>> {
            e.as_ref()
                .map(|e| {
                    let mut bound = self.bind_expr_inner(e, params)?;
                    param_as(&mut bound, DataType::Int64, params);
                    check_count_expr(&bound)?;
                    Ok(bound)
                })
                .transpose()
        };
        let limit_expr = bind_count(&select.limit_expr)?;
        let offset_expr = bind_count(&select.offset_expr)?;

        // Bind UNION / INTERSECT / EXCEPT [ALL] branches outside the left arm's FROM scope
        // (but with same CTEs).
        let mut unions = Vec::with_capacity(select.unions.len());
        if !select.unions.is_empty() {
            let saved_scope = self.scope_stack.pop();
            let saved_outer = self.outer_ref_stack.pop();
            let mut branch_res: Result<()> = Ok(());
            for (op, all, branch) in &select.unions {
                match self.bind_select(branch, params) {
                    Ok(bound_branch) => {
                        if bound_branch.output_schema.len() != projections.len() {
                            let op_name = match op {
                                SetOp::Union => "UNION",
                                SetOp::Intersect => "INTERSECT",
                                SetOp::Except => "EXCEPT",
                            };
                            branch_res = Err(invalid(format!(
                                "each {op_name} query must have the same number of columns (left has {}, right has {})",
                                projections.len(),
                                bound_branch.output_schema.len()
                            )));
                            break;
                        }
                        unions.push(BoundUnionBranch {
                            op: *op,
                            all: *all,
                            select: bound_branch,
                        });
                    }
                    Err(e) => {
                        branch_res = Err(e);
                        break;
                    }
                }
            }
            if let Some(s) = saved_scope {
                self.scope_stack.push(s);
            }
            if let Some(mut o) = saved_outer {
                for ub in &unions {
                    for b in &ub.select.outer_refs {
                        if !o.contains(b) {
                            o.push(*b);
                        }
                    }
                }
                self.outer_ref_stack.push(o);
            }
            branch_res?;
        }

        // Compute unified output schema (folding UNION branch column types so untyped NULLs,
        // `$n` parameters, and untyped string literals adopt their sibling branches' type).
        let mut output_schema: Vec<(String, DataType)> = projections
            .iter()
            .map(|p| (p.name.clone(), p.data_type))
            .collect();
        if !unions.is_empty() {
            for (col_idx, (_, col_dt)) in output_schema.iter_mut().enumerate() {
                let first_dt = projections
                    .get(col_idx)
                    .filter(|p| !is_untyped_text_literal(&p.expr))
                    .and_then(|p| p.expr.expr_type().as_data_type());
                let branch_dts = core::iter::once(first_dt).chain(
                    unions
                        .iter()
                        .map(|ub| bound_select_typed_col_type(&ub.select, col_idx)),
                );
                // Untyped `NULL`, `$n`, and string literals take their peers' type; typed arms
                // must share one.
                let mut common: Option<DataType> = None;
                for dt in branch_dts.flatten() {
                    common = Some(match common {
                        None => dt,
                        Some(prev) => prev.common_type(dt).ok_or_else(|| Error::InvalidQuery {
                            kind: rizzdb_core::QueryErrorKind::DatatypeMismatch,
                            message: format!("UNION types {prev:?} and {dt:?} cannot be matched"),
                        })?,
                    });
                }
                let common = common.or_else(|| {
                    let any_text_lit = projections
                        .get(col_idx)
                        .is_some_and(|p| is_untyped_text_literal(&p.expr))
                        || unions
                            .iter()
                            .any(|ub| bound_select_has_text_lit(&ub.select, col_idx));
                    any_text_lit.then_some(DataType::Text)
                });
                if let Some(common) = common {
                    *col_dt = common;
                    if let Some(proj) = projections.get_mut(col_idx) {
                        param_as(&mut proj.expr, common, params);
                        coerce_untyped_literal_to(&mut proj.expr, common, self.catalog)?;
                        proj.data_type = common;
                    }
                    for ub in &mut unions {
                        propagate_union_col_type(
                            &mut ub.select,
                            col_idx,
                            common,
                            params,
                            self.catalog,
                        )?;
                    }
                }
            }

            // PostgreSQL rule (`transformSetOperationStmt`): trailing set-operation `ORDER BY`
            // resolves strictly against the unified output schema (unqualified result column names
            // or ordinals only — never the first arm's `FROM` scope, qualified names, or arbitrary
            // expressions).
            for OrderItem { target, order } in &select.order_by {
                let bound_target = match target {
                    OrderTarget::Ordinal(ord) => {
                        if *ord == 0 || *ord > output_schema.len() {
                            if self.mode == BindMode::Strict {
                                return Err(Error::query_error(
                                    rizzdb_core::QueryErrorKind::InvalidColumnReference,
                                    format!(
                                        "ORDER BY position {ord} is out of range (1..={})",
                                        output_schema.len()
                                    ),
                                ));
                            }
                            BoundOrderTarget::OutputSlot(SlotId(0))
                        } else {
                            BoundOrderTarget::OutputSlot(SlotId(*ord - 1))
                        }
                    }
                    OrderTarget::Col(col) => {
                        if col.table.is_some() {
                            if self.mode == BindMode::Permissive {
                                BoundOrderTarget::Expr(TypedExpr::UnresolvedColumn(col.clone()))
                            } else {
                                return Err(invalid(
                                    "invalid UNION/INTERSECT/EXCEPT ORDER BY clause: only result column names or positions can be used",
                                ));
                            }
                        } else {
                            let alias_hits = order_output_hits(
                                col,
                                output_schema.iter().map(|(name, _)| name.as_str()),
                            );
                            match alias_hits.as_slice() {
                                [pos] => BoundOrderTarget::OutputSlot(SlotId(*pos)),
                                [pos, ..] => {
                                    if self.mode == BindMode::Strict {
                                        return Err(Error::query_error(
                                            rizzdb_core::QueryErrorKind::AmbiguousColumn,
                                            format!("ambiguous ORDER BY column {:?}", col.column),
                                        ));
                                    }
                                    BoundOrderTarget::OutputSlot(SlotId(*pos))
                                }
                                [] => {
                                    if self.mode == BindMode::Permissive {
                                        BoundOrderTarget::Expr(TypedExpr::UnresolvedColumn(
                                            col.clone(),
                                        ))
                                    } else {
                                        return Err(Error::UnknownColumnName {
                                            name: col.column.clone(),
                                        });
                                    }
                                }
                            }
                        }
                    }
                    OrderTarget::Agg { .. } | OrderTarget::Expr(_) => {
                        if self.mode == BindMode::Strict {
                            return Err(invalid(
                                "invalid UNION/INTERSECT/EXCEPT ORDER BY clause: only result column names or positions can be used",
                            ));
                        }
                        BoundOrderTarget::OutputSlot(SlotId(0))
                    }
                };
                if self.mode == BindMode::Strict
                    && let BoundOrderTarget::OutputSlot(slot) = &bound_target
                    && output_schema
                        .get(slot.0)
                        .is_some_and(|(_, dt)| !dt.is_orderable())
                {
                    return Err(invalid("ORDER BY on Json"));
                }
                order_by.push(BoundOrderItem {
                    target: bound_target,
                    order: *order,
                });
            }
        }

        let mut locking: Vec<BoundRowLock> = Vec::new();
        if !select.locking.is_empty() {
            if select.distinct {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "FOR UPDATE/SHARE is not allowed with DISTINCT clause".into(),
                });
            }
            if !group_by.is_empty() {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "FOR UPDATE/SHARE is not allowed with GROUP BY clause".into(),
                });
            }
            if having.is_some() {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "FOR UPDATE/SHARE is not allowed with HAVING clause".into(),
                });
            }
            if !unions.is_empty() {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "FOR UPDATE/SHARE is not allowed with UNION".into(),
                });
            }
            if crate::grouping::select_is_aggregate(select) {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "FOR UPDATE/SHARE is not allowed with aggregate functions".into(),
                });
            }

            // Collect base tables in FROM/JOIN order: `(relation_index, table_id, qualifier)`.
            let mut base_tables: Vec<(usize, TableId, String)> = Vec::new();
            if let Some(BoundFrom::Table { def, qualifier, .. }) = &bound_from {
                base_tables.push((0, def.id, qualifier.clone()));
            }
            for (i, j) in bound_joins.iter().enumerate() {
                if let BoundFrom::Table { def, qualifier, .. } = &j.right {
                    base_tables.push((i + 1, def.id, qualifier.clone()));
                }
            }

            let mut push_lock = |entry: BoundRowLock| {
                if let Some(existing) = locking
                    .iter_mut()
                    .find(|l| l.relation_index == entry.relation_index)
                {
                    existing.mode = existing.mode.max_mode(entry.mode);
                    existing.wait = entry.wait;
                } else {
                    locking.push(entry);
                }
            };

            for clause in &select.locking {
                if clause.of_tables.is_empty() {
                    for &(relation_index, table, _) in &base_tables {
                        push_lock(BoundRowLock {
                            table,
                            relation_index,
                            mode: clause.mode,
                            wait: clause.wait,
                        });
                    }
                } else {
                    for target_name in &clause.of_tables {
                        let found = base_tables
                            .iter()
                            .find(|(_, _, q)| q.eq_ignore_ascii_case(target_name));
                        let Some(&(relation_index, table, _)) = found else {
                            return Err(Error::InvalidQuery {
                                kind: rizzdb_core::QueryErrorKind::Syntax,
                                message: format!(
                                    "FOR UPDATE/SHARE OF table \"{target_name}\" not found in FROM clause"
                                ),
                            });
                        };
                        push_lock(BoundRowLock {
                            table,
                            relation_index,
                            mode: clause.mode,
                            wait: clause.wait,
                        });
                    }
                }
            }
        }

        let outer_refs = self.outer_ref_stack.last().cloned().unwrap_or_default();
        let scope = if let Some(top) = self.scope_stack.last_mut() {
            core::mem::replace(top, BindScope::new(scope_id))
        } else {
            BindScope::new(scope_id)
        };

        Ok(Box::new(BoundSelect {
            input_scope: scope,
            ctes: bound_ctes,
            distinct: select.distinct,
            from: bound_from,
            joins: bound_joins,
            filter,
            group_by,
            having,
            projections,
            order_by,
            limit: select.limit,
            offset: select.offset,
            limit_expr,
            offset_expr,
            unions,
            locking,
            output_schema,
            outer_refs,
            wildcard: select.items.iter().any(|it| {
                matches!(
                    it,
                    SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _)
                )
            }),
        }))
    }

    pub(super) fn bind_table_ref(
        &mut self,
        tr: &TableRef,
        params: &mut [Option<DataType>],
    ) -> Result<BoundTableRef> {
        let qualifier = tr.qualifier();
        if let Some(sub) = &tr.subquery {
            let bound = self.bind_select_boxed(sub, params)?;
            let mut cols = bound.output_schema.clone();
            apply_col_aliases(&tr.name, &mut cols, &tr.column_aliases)?;
            return Ok(BoundTableRef {
                from: BoundFrom::Subquery {
                    query: bound,
                    qualifier: qualifier.clone(),
                    columns: cols.clone(),
                },
                cols,
                qualifier,
                schema: None,
            });
        }
        if let Some((func_name, args)) = &tr.table_func {
            let mut bound_args: Vec<TypedExpr> = args
                .iter()
                .map(|a| self.bind_expr_inner(a, params))
                .collect::<Result<_>>()?;
            for arg in &bound_args {
                super::select::check_table_func_aggregates(arg)?;
            }
            infer_func_params(func_name, &mut bound_args, params);
            coerce_untyped_func_cmp_literals(func_name, &mut bound_args, self.catalog)?;
            let mut cols = table_func_columns(func_name, &bound_args, tr.with_ordinality);
            // Unnamed single-column SRFs (`generate_series`, `unnest`, `jsonb_object_keys`) name
            // their output column after the table alias; functions with named OUT parameters
            // (`jsonb_array_elements` -> `value`, `jsonb_each` -> `key, value`) keep those names
            // unless overridden by explicit column aliases `AS alias(c1, ...)`.
            let has_named_out = matches!(
                func_name.as_str(),
                "JSONB_ARRAY_ELEMENTS"
                    | "JSON_ARRAY_ELEMENTS"
                    | "JSONB_ARRAY_ELEMENTS_TEXT"
                    | "JSON_ARRAY_ELEMENTS_TEXT"
                    | "JSONB_EACH"
                    | "JSON_EACH"
                    | "JSONB_EACH_TEXT"
                    | "JSON_EACH_TEXT"
            );
            if !has_named_out {
                cols[0].0.clone_from(&tr.name);
            }
            apply_col_aliases(&tr.name, &mut cols, &tr.column_aliases)?;
            return Ok(BoundTableRef {
                from: BoundFrom::TableFunc {
                    name: func_name.clone(),
                    args: bound_args,
                    qualifier: qualifier.clone(),
                    columns: cols.clone(),
                    with_ordinality: tr.with_ordinality,
                },
                cols,
                qualifier,
                schema: None,
            });
        }
        if let Some(cte_cols) = self.cte_schemas.get(&tr.name) {
            let mut cols = cte_cols.to_vec();
            apply_col_aliases(&tr.name, &mut cols, &tr.column_aliases)?;
            return Ok(BoundTableRef {
                from: BoundFrom::CteRef {
                    cte_name: tr.name.clone(),
                    qualifier: qualifier.clone(),
                    columns: cols.clone(),
                },
                cols,
                qualifier,
                schema: None,
            });
        }
        match self.catalog.resolve_relation(&tr.name) {
            Ok(crate::ResolvedRelation::Table { id: tid, schema }) => {
                let def = self.catalog.table_def(tid)?;
                self.record_dep(ViewDep::Table {
                    table_id: tid,
                    column_id: None,
                });
                if !tr.is_schema_qualified {
                    let bare = strip_schema_prefix(&schema, &def.name, &tr.name);
                    let qualified = crate::quote_qualified_ident(&schema, bare);
                    self.record_star_expansion(tr.name_span, qualified);
                }
                let mut cols: Vec<(String, DataType)> = def
                    .live_columns()
                    .map(|(_, c)| (c.name.clone(), c.data_type))
                    .collect();
                apply_col_aliases(&tr.name, &mut cols, &tr.column_aliases)?;
                Ok(BoundTableRef {
                    from: BoundFrom::Table {
                        table_id: tid,
                        def,
                        qualifier: qualifier.clone(),
                        emit_row_id: false,
                    },
                    cols,
                    qualifier,
                    schema: tr.alias.is_none().then_some(schema),
                })
            }
            Ok(crate::ResolvedRelation::View { def: view, schema }) => {
                self.check_bind_budget()?;
                let key = view.name.to_ascii_lowercase();
                if self.view_stack.contains(&key) {
                    return Err(invalid(format!(
                        "infinite recursion detected in rules for relation {:?}",
                        view.name
                    )));
                }
                if self.view_stack.len() >= 16 {
                    return Err(invalid("view nesting depth limit exceeded"));
                }
                self.view_expansions += 1;
                if self.view_expansions > MAX_VIEW_EXPANSIONS {
                    return Err(invalid("view expansion limit exceeded"));
                }
                self.record_dep(ViewDep::View {
                    name: view.name.clone(),
                });
                if !tr.is_schema_qualified {
                    let bare = strip_schema_prefix(&schema, &view.name, &tr.name);
                    let qualified = crate::quote_qualified_ident(&schema, bare);
                    self.record_star_expansion(tr.name_span, qualified);
                }
                let view_stmt = crate::parser::parse_select_only(&view.sql)?;
                // Views bind in an isolated lexical scope: outer CTEs and outer query
                // columns must never leak into a persisted view definition.
                let saved_ctes = core::mem::take(&mut self.cte_schemas);
                let saved_scopes = core::mem::take(&mut self.scope_stack);
                self.view_stack.push(key);
                let bound_res = self.bind_select(&view_stmt, &mut []);
                self.view_stack.pop();
                self.scope_stack = saved_scopes;
                self.cte_schemas = saved_ctes;
                let mut bound = bound_res?;
                let mut cols = bound.output_schema.clone();
                if !view.columns.is_empty() && view.columns.len() == cols.len() {
                    for (dst, (vname, _)) in cols.iter_mut().zip(&view.columns) {
                        dst.0.clone_from(vname);
                    }
                    bound.output_schema = cols.clone();
                    for (proj, (vname, _)) in bound.projections.iter_mut().zip(&view.columns) {
                        proj.name.clone_from(vname);
                    }
                }
                apply_col_aliases(&tr.name, &mut cols, &tr.column_aliases)?;
                Ok(BoundTableRef {
                    from: BoundFrom::Subquery {
                        query: Box::new(bound),
                        qualifier: qualifier.clone(),
                        columns: cols.clone(),
                    },
                    cols,
                    qualifier,
                    schema: tr.alias.is_none().then_some(schema),
                })
            }
            Err(_e) if self.mode == BindMode::Permissive => Ok(BoundTableRef {
                from: BoundFrom::Virtual {
                    name: tr.name.clone(),
                    qualifier: qualifier.clone(),
                    columns: Vec::new(),
                },
                cols: Vec::new(),
                qualifier,
                schema: None,
            }),
            Err(e) => Err(e),
        }
    }
}

/// Strips `schema.` from `canonical` without splitting literal dots inside an unqualified relation
/// name (e.g. `"a.b"` in schema `"public"` or `"public.foo"` written literally as `"public.foo"`).
fn strip_schema_prefix<'a>(schema: &str, canonical: &'a str, written: &str) -> &'a str {
    if canonical.eq_ignore_ascii_case(written) {
        return canonical;
    }
    let expected = if schema.is_empty() { "public" } else { schema };
    canonical
        .split_once('.')
        .filter(|(prefix, rest)| prefix.eq_ignore_ascii_case(expected) && !rest.is_empty())
        .map_or(canonical, |(_, rest)| rest)
}
