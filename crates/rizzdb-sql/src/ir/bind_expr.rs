//! Expression, cast, function, aggregate, window, and subquery binding.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use super::*;

impl<'a, C: CatalogLookup> SqlBinder<'a, C> {
    /// Binds `expr` against a scope lent for the call instead of copied, with optional parameter
    /// type inference.
    pub(crate) fn bind_expr_lent(
        &mut self,
        expr: &SqlExpr,
        scope: &mut BindScope,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let id = scope.scope_id;
        self.next_scope_id = self.next_scope_id.max(id.0.wrapping_add(1));
        self.scope_stack
            .push(core::mem::replace(scope, BindScope::new(id)));
        let res = self.bind_expr_inner(expr, params);
        *scope = self.scope_stack.pop().expect("the lent scope is on top");
        res
    }

    pub(super) fn bind_expr_inner(
        &mut self,
        expr: &SqlExpr,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let Some(next) = self.depth.try_enter() else {
            crate::limits::Limit::TreeDepth.check(usize::MAX, || "binder nesting".into())?;
            unreachable!("Limit::TreeDepth.check rejects usize::MAX");
        };
        let prev = self.depth;
        self.depth = next;
        let res = self.bind_expr_body(expr, params);
        self.depth = prev;
        res
    }

    fn bind_expr_body(
        &mut self,
        expr: &SqlExpr,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        self.check_bind_budget()?;
        Ok(match expr {
            SqlExpr::Column(col) => self.bind_column(col, params)?,
            SqlExpr::Literal(v) => TypedExpr::Literal(v.clone(), ExprType::of_value(v)),
            SqlExpr::Param(idx) => {
                let ty = idx
                    .checked_sub(1)
                    .and_then(|i| params.get(i).copied().flatten())
                    .map_or(ExprType::Unknown, ExprType::Known);
                TypedExpr::Param { index: *idx, ty }
            }
            SqlExpr::Cast { expr, target } => self.bind_cast_expr(expr, target, params)?,
            SqlExpr::Neg(inner) => {
                let bound = self.bind_expr_inner(inner, params)?;
                return finish_neg(self.mode, bound);
            }
            SqlExpr::BinOp(op, a, b) => {
                // Flatten left-deep arithmetic spines iteratively so legal `Limit::ArithChain`
                // chains consume O(1) call-stack depth during binding.
                let mut steps = vec![(*op, b.as_ref())];
                let mut cur = a.as_ref();
                while let SqlExpr::BinOp(next_op, next_lhs, next_rhs) = cur {
                    self.check_bind_budget()?;
                    steps.push((*next_op, next_rhs.as_ref()));
                    cur = next_lhs.as_ref();
                }
                let mut acc = self.bind_expr_inner(cur, params)?;
                while let Some((step_op, rhs_expr)) = steps.pop() {
                    let rhs = self.bind_expr_inner(rhs_expr, params)?;
                    acc = finish_binop(self.mode, step_op, acc, rhs, params)?;
                }
                return Ok(acc);
            }
            SqlExpr::Cmp(op, a, b)
                if matches!(a.as_ref(), SqlExpr::Row(_))
                    || matches!(b.as_ref(), SqlExpr::Row(_)) =>
            {
                self.bind_row_cmp(*op, a, b, params)?
            }
            SqlExpr::Cmp(op, a, b) => {
                let mut lhs = self.bind_expr_inner(a, params)?;
                let mut rhs = self.bind_expr_inner(b, params)?;
                propagate_binary_param_types(&mut lhs, &mut rhs, params);
                coerce_untyped_cmp_pair(&mut lhs, &mut rhs, self.catalog)?;
                check_comparable_pair(&lhs, &rhs, &format!("{op:?}"))?;
                check_ordered_json_cmp(&lhs, &rhs, !matches!(op, CmpOp::Eq | CmpOp::Ne))?;
                TypedExpr::Cmp {
                    op: *op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                }
            }
            SqlExpr::And(a, b) | SqlExpr::Or(a, b) => {
                let lhs = self.bind_expr_inner(a, params)?;
                let rhs = self.bind_expr_inner(b, params)?;
                return finish_bool_binop(
                    self.mode,
                    matches!(expr, SqlExpr::And(..)),
                    lhs,
                    rhs,
                    params,
                );
            }
            SqlExpr::Not(a) => {
                let mut inner = self.bind_expr_inner(a, params)?;
                if let TypedExpr::RowInList { negated, .. } = &mut inner {
                    *negated = !*negated;
                    return Ok(inner);
                }
                return finish_not(self.mode, inner, params);
            }
            SqlExpr::IsNull(a) => {
                if let SqlExpr::Row(elems) = a.as_ref() {
                    self.bind_row_is_null(elems, false, params)?
                } else {
                    TypedExpr::IsNull(Box::new(self.bind_expr_inner(a, params)?))
                }
            }
            SqlExpr::IsNotNull(a) => {
                if let SqlExpr::Row(elems) = a.as_ref() {
                    self.bind_row_is_null(elems, true, params)?
                } else {
                    TypedExpr::Not(Box::new(TypedExpr::IsNull(Box::new(
                        self.bind_expr_inner(a, params)?,
                    ))))
                }
            }
            SqlExpr::Row(_) => {
                return Err(Error::Unsupported {
                    message: "standalone or nested row constructors are not supported".into(),
                });
            }
            SqlExpr::Like {
                expr,
                pattern,
                negated,
            } => self.bind_like_expr(expr, pattern, *negated, params)?,
            SqlExpr::Case {
                operand,
                branches,
                else_expr,
            } => self.bind_case_expr(operand.as_deref(), branches, else_expr.as_deref(), params)?,
            SqlExpr::Func { name, args, .. }
                if matches!(name.as_str(), "IS_DISTINCT_FROM" | "IS_NOT_DISTINCT_FROM")
                    && args.len() == 2
                    && args.iter().any(|a| matches!(a, SqlExpr::Row(_))) =>
            {
                self.bind_row_distinct_from(
                    &args[0],
                    &args[1],
                    name == "IS_NOT_DISTINCT_FROM",
                    params,
                )?
            }
            SqlExpr::Func { name, args, .. }
                if name == "PG_IN_LIST" && args.iter().any(|a| matches!(a, SqlExpr::Row(_))) =>
            {
                self.bind_row_in_list(args, params)?
            }
            SqlExpr::Func { name, args, .. }
                if matches!(name.as_str(), "PG_BETWEEN" | "PG_BETWEEN_SYMMETRIC")
                    && args.iter().any(|a| matches!(a, SqlExpr::Row(_))) =>
            {
                self.bind_row_between(args, name == "PG_BETWEEN_SYMMETRIC", params)?
            }
            SqlExpr::Func { name, args, .. } if name == "CONCAT_OP" && args.len() == 2 => {
                // Flatten left-deep `||` concatenation chains iteratively so legal
                // `Limit::ArithChain` chains consume O(1) call-stack depth during binding.
                let mut steps = vec![&args[1]];
                let mut cur = &args[0];
                while let SqlExpr::Func {
                    name: next_name,
                    args: next_args,
                    ..
                } = cur
                    && next_name == "CONCAT_OP"
                    && next_args.len() == 2
                {
                    self.check_bind_budget()?;
                    steps.push(&next_args[1]);
                    cur = &next_args[0];
                }
                let mut acc = self.bind_expr_inner(cur, params)?;
                while let Some(rhs_expr) = steps.pop() {
                    let rhs = self.bind_expr_inner(rhs_expr, params)?;
                    acc = finish_concat_op(acc, rhs, params, self.catalog)?;
                }
                return Ok(acc);
            }
            SqlExpr::Func {
                name,
                args,
                arg0_str_span,
            } => self.bind_func_or_dot_path(name, args, *arg0_str_span, params)?,
            SqlExpr::Agg {
                func,
                arg,
                delim,
                filter,
                order_by,
            } => self.bind_agg_expr(
                *func,
                arg.as_deref(),
                delim.as_deref(),
                filter.as_deref(),
                order_by.as_deref().map(Vec::as_slice),
                params,
            )?,
            SqlExpr::Window(w) => self.bind_window_expr(
                &w.func_name,
                w.distinct,
                &w.args,
                w.filter.as_deref(),
                &w.over,
                params,
            )?,
            SqlExpr::Exists { subquery, negated } => {
                self.bind_exists_expr(subquery, *negated, params)?
            }
            SqlExpr::InSubquery {
                expr,
                subquery,
                negated,
            } => self.bind_in_subquery_expr(expr, subquery, *negated, params)?,
            SqlExpr::ScalarSubquery(subquery) => {
                self.bind_scalar_subquery_expr(subquery, params)?
            }
            SqlExpr::ArraySubquery(subquery) => self.bind_array_subquery_expr(subquery, params)?,
        })
    }

    #[inline(never)]
    pub(super) fn bind_cast_expr(
        &mut self,
        expr: &SqlExpr,
        target: &SqlCastTarget,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let target = self.resolve_sql_cast_target(target)?;
        let inner = self.bind_expr_inner(expr, params)?;
        if let TypedExpr::Param { index, .. } = &inner {
            set_param(params, *index, target.output_data_type());
        }
        if let Some(folded) = self.try_fold_enum_cast(&inner, &target)? {
            return Ok(folded);
        }
        if !matches!(inner, TypedExpr::Literal(Value::Null, _))
            && let Some(from) = inner.data_type()
            && !DataType::can_cast_to(from, &target)
        {
            return Err(Error::query_error(
                rizzdb_core::QueryErrorKind::CannotCoerce,
                format!(
                    "cannot cast type {} to {}",
                    from.pg_type_name(),
                    target.display_sql()
                ),
            ));
        }
        Ok(TypedExpr::Cast {
            expr: Box::new(inner),
            target,
        })
    }

    #[inline(never)]
    pub(super) fn bind_like_expr(
        &mut self,
        expr: &SqlExpr,
        pattern: &SqlExpr,
        negated: bool,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let mut lhs = self.bind_expr_inner(expr, params)?;
        let mut pat = self.bind_expr_inner(pattern, params)?;
        param_as(&mut lhs, DataType::Text, params);
        param_as(&mut pat, DataType::Text, params);
        check_text_operand(&lhs, "LIKE")?;
        check_text_operand(&pat, "LIKE")?;
        Ok(TypedExpr::Like {
            expr: Box::new(lhs),
            pattern: Box::new(pat),
            negated,
        })
    }

    #[inline(never)]
    pub(super) fn bind_case_expr(
        &mut self,
        operand: Option<&SqlExpr>,
        branches: &[(SqlExpr, SqlExpr)],
        else_expr: Option<&SqlExpr>,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let mut bound_op = operand
            .map(|e| self.bind_expr_inner(e, params))
            .transpose()?;
        let mut bound_branches = Vec::with_capacity(branches.len());
        for (w, t) in branches {
            let mut bw = self.bind_expr_inner(w, params)?;
            match &mut bound_op {
                Some(op) => {
                    propagate_binary_param_types(op, &mut bw, params);
                    coerce_untyped_cmp_pair(op, &mut bw, self.catalog)?;
                    if self.mode == BindMode::Strict {
                        check_comparable_pair(op, &bw, "CASE")?;
                    }
                }
                None => {
                    param_as(&mut bw, DataType::Bool, params);
                    if self.mode == BindMode::Strict
                        && let ExprType::Known(dt) = bw.expr_type()
                        && dt != DataType::Bool
                    {
                        return Err(Error::query_error(
                            rizzdb_core::QueryErrorKind::DatatypeMismatch,
                            format!("CASE WHEN condition must be boolean, found {:?}", Some(dt)),
                        ));
                    }
                }
            }
            let bt = self.bind_expr_inner(t, params)?;
            bound_branches.push((bw, bt));
        }
        let mut bound_else = else_expr
            .map(|e| self.bind_expr_inner(e, params))
            .transpose()?;
        params_as_common(
            bound_branches
                .iter_mut()
                .map(|(_, t)| t)
                .chain(bound_else.as_mut())
                .collect(),
            params,
        );
        check_branch_types(
            "CASE",
            bound_branches
                .iter()
                .map(|(_, t)| t)
                .chain(bound_else.as_ref()),
        )?;
        let ty = ExprType::fold_common(
            bound_branches
                .iter()
                .map(|(_, t)| t.expr_type())
                .chain(bound_else.as_ref().map(TypedExpr::expr_type)),
        );
        Ok(TypedExpr::Case {
            operand: bound_op.map(Box::new),
            branches: bound_branches,
            else_expr: bound_else.map(Box::new),
            ty,
        })
    }

    #[inline(never)]
    pub(super) fn bind_func_expr(
        &mut self,
        name: &str,
        args: &[SqlExpr],
        arg0_str_span: Option<(u32, u32)>,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        // Desugar whole-row `row_to_json(t)` / `to_jsonb(t)` / `to_json(t)` when `t` names a
        // relation qualifier in scope into `JSONB_BUILD_OBJECT('c1', t.c1, 'c2', t.c2, ...)`.
        if matches!(name, "ROW_TO_JSON" | "TO_JSONB" | "TO_JSON")
            && (args.len() == 1 || (name == "ROW_TO_JSON" && args.len() == 2))
            && let SqlExpr::Column(col) = &args[0]
            && col.table.is_none()
        {
            let prefer_table =
                name == "ROW_TO_JSON" || self.resolve_col(col).ok().flatten().is_none();
            if prefer_table {
                type RowJsonEntries = Vec<(String, TypedExpr, Vec<ColumnBinding>)>;
                let mut found_entries: Option<(u16, RowJsonEntries)> = None;
                for (rev_idx, scope) in self.scope_stack.iter().rev().enumerate() {
                    let depth = u16::try_from(rev_idx).unwrap_or(u16::MAX);
                    let cols: Vec<_> = scope
                        .qualified_star(&col.column)
                        .map(|e| {
                            let expr = e.to_expr(depth);
                            let mut outer = Vec::new();
                            if depth > 0 {
                                let mut b = e.binding;
                                b.depth = depth;
                                outer.push(b);
                                for cb in &e.coalesce_with {
                                    let mut b2 = *cb;
                                    b2.depth = depth;
                                    outer.push(b2);
                                }
                            }
                            (e.name.clone(), expr, outer)
                        })
                        .collect();
                    if !cols.is_empty() {
                        found_entries = Some((depth, cols));
                        break;
                    }
                }
                if let Some((_depth, cols)) = found_entries {
                    let mut build_args = Vec::with_capacity(cols.len() * 2);
                    for (cname, cexpr, outer) in cols {
                        if !outer.is_empty()
                            && let Some(outer_refs) = self.outer_ref_stack.last_mut()
                        {
                            for b in outer {
                                if !outer_refs.contains(&b) {
                                    outer_refs.push(b);
                                }
                            }
                        }
                        build_args.push(TypedExpr::Literal(
                            Value::text(&cname),
                            ExprType::Known(DataType::Text),
                        ));
                        build_args.push(cexpr);
                    }
                    return Ok(TypedExpr::Func {
                        name: "JSONB_BUILD_OBJECT".to_owned(),
                        args: build_args,
                        ty: ExprType::Known(DataType::Json),
                    });
                }
            }
        }
        let mut bound_args: Vec<TypedExpr> = args
            .iter()
            .map(|a| self.bind_expr_inner(a, params))
            .collect::<Result<_>>()?;
        infer_func_params(name, &mut bound_args, params);
        coerce_untyped_func_cmp_literals(name, &mut bound_args, self.catalog)?;
        if let Some(enum_expr) = self.try_bind_enum_builtin(name, &mut bound_args)? {
            return Ok(enum_expr);
        }
        if matches!(name, "NEXTVAL" | "CURRVAL" | "SETVAL")
            && self.capturing_view()
            && let Some(seq_name) = extract_sequence_arg_name(bound_args.first())
        {
            let parsed_seq = rizzdb_core::ParsedObjectName::parse_sql_ident(&seq_name);
            // Qualify unqualified sequence-name string literals at bind time so later
            // `search_path` changes cannot redirect view evaluation to a different schema.
            let resolved_obj = self.catalog.resolve_sequence(&parsed_seq);
            if parsed_seq.schema.is_none()
                && let Some(ref obj) = resolved_obj
            {
                let qualified_ident =
                    crate::quote_qualified_ident_if_needed(obj.schema(), obj.name());
                let qualified = format!("'{}'", qualified_ident.replace('\'', "''"));
                let span = arg0_str_span.map(|(s, e)| (s as usize, e as usize));
                self.record_star_expansion(span, qualified);
            }
            let dep_name = resolved_obj.unwrap_or_else(|| match parsed_seq.schema {
                Some(sch) => rizzdb_core::ObjectName::new(sch, parsed_seq.name),
                None => rizzdb_core::ObjectName::in_public(parsed_seq.name),
            });
            self.record_dep(ViewDep::Sequence { name: dep_name });
        }
        if matches!(name, "COALESCE" | "GREATEST" | "LEAST") {
            check_branch_types(name, &bound_args)?;
        }
        if matches!(name, "IS_DISTINCT_FROM" | "IS_NOT_DISTINCT_FROM" | "NULLIF")
            && bound_args.len() == 2
        {
            check_comparable_pair(&bound_args[0], &bound_args[1], name)?;
        }
        if matches!(name, "PG_IN_LIST" | "PG_BETWEEN" | "PG_BETWEEN_SYMMETRIC")
            && bound_args.len() >= 2
        {
            for rhs in &bound_args[1..] {
                check_comparable_pair(&bound_args[0], rhs, name)?;
                if matches!(name, "PG_BETWEEN" | "PG_BETWEEN_SYMMETRIC") {
                    check_ordered_json_cmp(&bound_args[0], rhs, true)?;
                }
            }
        }
        if matches!(name, "PG_CMP_ANY_LIST" | "PG_CMP_ALL_LIST") && bound_args.len() >= 3 {
            let ordered = matches!(
                &bound_args[0],
                TypedExpr::Literal(Value::Text(op), _) if !matches!(&**op, "=" | "<>" | "!=")
            );
            for rhs in &bound_args[2..] {
                check_comparable_pair(&bound_args[1], rhs, name)?;
                check_ordered_json_cmp(&bound_args[1], rhs, ordered)?;
            }
        }
        if matches!(name, "PG_CMP_ANY_ARRAY" | "PG_CMP_ALL_ARRAY") && bound_args.len() == 3 {
            let ordered = matches!(
                &bound_args[0],
                TypedExpr::Literal(Value::Text(op), _) if !matches!(&**op, "=" | "<>" | "!=")
            );
            match bound_args[2].data_type() {
                Some(DataType::Array(elem)) => {
                    let elem_dt = elem.to_data_type();
                    if let Some(lhs_dt) = bound_args[1].data_type()
                        && !matches!(
                            bound_args[1],
                            TypedExpr::Literal(Value::Null, ExprType::Null | ExprType::Unknown)
                        )
                    {
                        if rizzdb_core::BinaryTypeCoercer::comparison_type(lhs_dt, elem_dt)
                            .is_none()
                        {
                            return Err(Error::query_error(
                                rizzdb_core::QueryErrorKind::UndefinedFunction,
                                format!(
                                    "operator does not exist: {} {name} {}[]",
                                    lhs_dt.pg_type_name(),
                                    elem_dt.pg_type_name()
                                ),
                            ));
                        }
                        if ordered && (lhs_dt == DataType::Json || elem_dt == DataType::Json) {
                            return Err(invalid("Json supports only = and <>"));
                        }
                    }
                }
                Some(DataType::Text) | None => {}
                Some(other) if self.mode == BindMode::Strict => {
                    return Err(invalid(format!(
                        "op ANY/ALL (array) requires array on right side, found {}",
                        other.pg_type_name()
                    )));
                }
                Some(_) => {}
            }
        }
        if matches!(
            name,
            "PG_IS_TRUE"
                | "PG_IS_NOT_TRUE"
                | "PG_IS_FALSE"
                | "PG_IS_NOT_FALSE"
                | "PG_IS_UNKNOWN"
                | "PG_IS_NOT_UNKNOWN"
        ) && bound_args.len() == 1
            && self.mode == BindMode::Strict
            && let ExprType::Known(dt) = bound_args[0].expr_type()
            && dt != DataType::Bool
        {
            return Err(invalid(format!(
                "argument of IS TRUE/FALSE/UNKNOWN must be type boolean, not type {}",
                dt.pg_type_name()
            )));
        }
        if matches!(
            name,
            "PG_LIKE_ESCAPE" | "PG_ILIKE_ESCAPE" | "PG_REGEX_MATCH" | "PG_REGEX_IMATCH"
        ) && bound_args.len() >= 2
        {
            check_text_operand(&bound_args[0], name)?;
            check_text_operand(&bound_args[1], name)?;
        }
        if matches!(name, "LOWER" | "UPPER") && bound_args.len() == 1 {
            check_text_operand(&bound_args[0], name)?;
        }
        if name == "PG_ARRAY" && !bound_args.is_empty() {
            params_as_common(bound_args.iter_mut().collect(), params);
            check_branch_types("ARRAY", &bound_args)?;
            let common = rizzdb_core::select_common_type_opt(
                bound_args
                    .iter()
                    .filter(|e| !is_untyped_text_literal(e))
                    .filter_map(TypedExpr::data_type)
                    .map(Some),
            );
            if let Some(dt) = common
                && dt != DataType::Text
            {
                for a in &mut bound_args {
                    coerce_untyped_literal_to(a, dt, self.catalog)?;
                }
            }
        }
        if name == "CONCAT_OP" && bound_args.len() == 2 {
            let rhs = bound_args.pop().expect("len == 2");
            let lhs = bound_args.pop().expect("len == 2");
            return finish_concat_op(lhs, rhs, params, self.catalog);
        }
        if matches!(name, "OP_CONTAINS" | "OP_CONTAINED") && bound_args.len() == 2 {
            let rhs = bound_args.pop().expect("len == 2");
            let lhs = bound_args.pop().expect("len == 2");
            return finish_contains_op(name == "OP_CONTAINS", lhs, rhs, params, self.catalog);
        }
        if name == "ARRAY_APPEND" && bound_args.len() == 2 {
            if let Some(e) = bound_args[0].data_type().and_then(DataType::array_elem) {
                if is_untyped_text_literal(&bound_args[1]) {
                    coerce_untyped_literal_to(&mut bound_args[1], e, self.catalog)?;
                } else if !matches!(bound_args[1], TypedExpr::Literal(Value::Null, _))
                    && let Some(s) = bound_args[1].data_type()
                {
                    if e.common_type(s).is_none() {
                        return Err(Error::query_error(
                            rizzdb_core::QueryErrorKind::DatatypeMismatch,
                            format!(
                                "ARRAY_APPEND types {} and {} cannot be matched",
                                e.pg_type_name(),
                                s.pg_type_name()
                            ),
                        ));
                    }
                    narrow_int_literal_to_elem(&mut bound_args[1], e);
                }
            }
        } else if name == "ARRAY_PREPEND" && bound_args.len() == 2 {
            if let Some(e) = bound_args[1].data_type().and_then(DataType::array_elem) {
                if is_untyped_text_literal(&bound_args[0]) {
                    coerce_untyped_literal_to(&mut bound_args[0], e, self.catalog)?;
                } else if !matches!(bound_args[0], TypedExpr::Literal(Value::Null, _))
                    && let Some(s) = bound_args[0].data_type()
                {
                    if e.common_type(s).is_none() {
                        return Err(Error::query_error(
                            rizzdb_core::QueryErrorKind::DatatypeMismatch,
                            format!(
                                "ARRAY_PREPEND types {} and {} cannot be matched",
                                s.pg_type_name(),
                                e.pg_type_name()
                            ),
                        ));
                    }
                    narrow_int_literal_to_elem(&mut bound_args[0], e);
                }
            }
        } else if name == "ARRAY_CAT"
            && bound_args.len() == 2
            && let (Some(e1), Some(e2)) = (
                bound_args[0].data_type().and_then(DataType::array_elem),
                bound_args[1].data_type().and_then(DataType::array_elem),
            )
            && e1.common_type(e2).is_none()
        {
            return Err(Error::query_error(
                rizzdb_core::QueryErrorKind::DatatypeMismatch,
                format!(
                    "ARRAY_CAT types {} and {} cannot be matched",
                    e1.pg_type_name(),
                    e2.pg_type_name()
                ),
            ));
        }
        let ty = TypedExpr::infer_func_type(name, &bound_args);
        Ok(TypedExpr::Func {
            name: name.to_owned(),
            args: bound_args,
            ty,
        })
    }

    /// Binds a `WHERE` / `HAVING` / `JOIN ON` condition, which must be boolean (or `NULL`).
    pub(super) fn bind_condition(
        &mut self,
        expr: &SqlExpr,
        clause: &str,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let mut bound = self.bind_expr_inner(expr, params)?;
        param_as(&mut bound, DataType::Bool, params);
        if self.mode == BindMode::Strict
            && let ExprType::Known(dt) = bound.expr_type()
            && dt != DataType::Bool
        {
            return Err(Error::query_error(
                rizzdb_core::QueryErrorKind::DatatypeMismatch,
                format!("{clause} condition must be boolean, found {:?}", Some(dt)),
            ));
        }
        Ok(bound)
    }

    /// Single-authority bind-time operand validation for aggregate functions (regular aggregates,
    /// `SELECT`/`ORDER BY` shorthand aggregates, and aggregate window functions).
    pub(super) fn validate_agg_operand(
        &self,
        func: AggFunc,
        arg: Option<&mut TypedExpr>,
        params: &mut [Option<DataType>],
    ) -> Result<()> {
        let Some(a) = arg else {
            return Ok(());
        };
        if matches!(func, AggFunc::BoolAnd | AggFunc::BoolOr) {
            param_as(a, DataType::Bool, params);
        }
        if self.mode != BindMode::Strict {
            return Ok(());
        }
        let ExprType::Known(dt) = a.expr_type() else {
            return Ok(());
        };
        match func {
            AggFunc::BoolAnd | AggFunc::BoolOr if dt != DataType::Bool => Err(invalid(format!(
                "{} requires boolean argument, found {dt:?}",
                func.name()
            ))),
            AggFunc::Sum | AggFunc::SumDistinct if dt.sum_type().is_none() => {
                Err(Error::query_error(
                    rizzdb_core::QueryErrorKind::UndefinedFunction,
                    format!(
                        "function {}({}) does not exist",
                        func.name(),
                        dt.pg_type_name()
                    ),
                ))
            }
            AggFunc::Avg | AggFunc::AvgDistinct if dt.avg_type().is_none() => {
                Err(Error::query_error(
                    rizzdb_core::QueryErrorKind::UndefinedFunction,
                    format!(
                        "function {}({}) does not exist",
                        func.name(),
                        dt.pg_type_name()
                    ),
                ))
            }
            AggFunc::StddevSamp
            | AggFunc::StddevSampDistinct
            | AggFunc::StddevPop
            | AggFunc::StddevPopDistinct
            | AggFunc::VarSamp
            | AggFunc::VarSampDistinct
            | AggFunc::VarPop
            | AggFunc::VarPopDistinct
                if !dt.is_numeric() =>
            {
                Err(Error::query_error(
                    rizzdb_core::QueryErrorKind::UndefinedFunction,
                    format!(
                        "function {}({}) does not exist",
                        func.name(),
                        dt.pg_type_name()
                    ),
                ))
            }
            AggFunc::PercentileCont if !dt.is_numeric() && dt != DataType::Interval => {
                Err(Error::query_error(
                    rizzdb_core::QueryErrorKind::UndefinedFunction,
                    format!(
                        "function percentile_cont(double precision, {}) does not exist",
                        dt.pg_type_name()
                    ),
                ))
            }
            AggFunc::PercentileDisc if !dt.is_orderable() => Err(Error::query_error(
                rizzdb_core::QueryErrorKind::UndefinedFunction,
                format!(
                    "function percentile_disc(double precision, {}) does not exist",
                    dt.pg_type_name()
                ),
            )),
            AggFunc::Min | AggFunc::Max
                if matches!(
                    dt,
                    DataType::Json | DataType::Array(rizzdb_core::ArrayElemType::Json)
                ) =>
            {
                Err(invalid("MIN/MAX is not supported on Json"))
            }
            _ => Ok(()),
        }
    }

    #[inline(never)]
    pub(super) fn bind_agg_expr(
        &mut self,
        func: AggFunc,
        arg: Option<&SqlExpr>,
        delim: Option<&SqlExpr>,
        filter: Option<&SqlExpr>,
        order_by: Option<&[(SqlExpr, Order)]>,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let mut bound_arg = arg.map(|a| self.bind_expr_inner(a, params)).transpose()?;
        if func == AggFunc::JsonbObjectAgg
            && let Some(a) = bound_arg.as_mut()
        {
            param_as(a, DataType::Text, params);
        }
        self.validate_agg_operand(func, bound_arg.as_mut(), params)?;
        let bound_delim = delim
            .map(|d| {
                let mut bd = self.bind_expr_inner(d, params)?;
                if matches!(func, AggFunc::StringAgg | AggFunc::StringAggDistinct) {
                    param_as(&mut bd, DataType::Text, params);
                } else if matches!(func, AggFunc::PercentileCont | AggFunc::PercentileDisc) {
                    param_as(&mut bd, DataType::Float64, params);
                }
                Ok::<_, Error>(bd)
            })
            .transpose()?;
        let bound_filter = filter
            .map(|f| self.bind_condition(f, "FILTER", params))
            .transpose()?;
        let bound_order = match order_by {
            Some(obs) if !obs.is_empty() => {
                let mut out = Vec::with_capacity(obs.len());
                for (oe, ord) in obs {
                    let be = self.bind_expr_inner(oe, params)?;
                    out.push(BoundWindowOrder {
                        expr: be,
                        order: *ord,
                    });
                }
                Some(Box::new(out))
            }
            _ => None,
        };
        let ty = agg_expr_output_type(
            func,
            bound_arg.as_ref().and_then(TypedExpr::describe_data_type),
            bound_delim.as_ref().and_then(TypedExpr::describe_data_type),
        );
        Ok(TypedExpr::Agg {
            func,
            arg: bound_arg.map(Box::new),
            delim: bound_delim.map(Box::new),
            filter: bound_filter.map(Box::new),
            order_by: bound_order,
            ty,
        })
    }

    #[inline(never)]
    pub(super) fn bind_window_expr(
        &mut self,
        func_name: &str,
        distinct: bool,
        args: &[SqlExpr],
        filter: Option<&SqlExpr>,
        over: &SqlWindowOver,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        if self.in_window && self.mode == BindMode::Strict {
            return Err(invalid("window function calls cannot be nested"));
        }
        let win_func = match func_name {
            "ROW_NUMBER" => WindowFunc::RowNumber,
            "RANK" => WindowFunc::Rank,
            "DENSE_RANK" => WindowFunc::DenseRank,
            "PERCENT_RANK" => WindowFunc::PercentRank,
            "CUME_DIST" => WindowFunc::CumeDist,
            "NTILE" => WindowFunc::Ntile,
            "LAG" => WindowFunc::Lag,
            "LEAD" => WindowFunc::Lead,
            "FIRST_VALUE" => WindowFunc::FirstValue,
            "LAST_VALUE" => WindowFunc::LastValue,
            "NTH_VALUE" => WindowFunc::NthValue,
            "COUNT" => WindowFunc::Agg(if distinct {
                AggFunc::CountDistinct
            } else {
                AggFunc::Count
            }),
            "SUM" => WindowFunc::Agg(if distinct {
                AggFunc::SumDistinct
            } else {
                AggFunc::Sum
            }),
            "AVG" => WindowFunc::Agg(if distinct {
                AggFunc::AvgDistinct
            } else {
                AggFunc::Avg
            }),
            "MIN" => WindowFunc::Agg(if distinct {
                AggFunc::Min.distinct()
            } else {
                AggFunc::Min
            }),
            "MAX" => WindowFunc::Agg(if distinct {
                AggFunc::Max.distinct()
            } else {
                AggFunc::Max
            }),
            other => {
                return Err(invalid(format!(
                    "function {other} cannot be used as a window function"
                )));
            }
        };
        if !matches!(win_func, WindowFunc::Agg(_)) {
            if distinct {
                return Err(invalid(format!(
                    "DISTINCT is not supported on window function {func_name}"
                )));
            }
            if filter.is_some() {
                return Err(invalid(format!(
                    "FILTER is not implemented for non-aggregate window function {func_name}"
                )));
            }
        }
        match win_func {
            WindowFunc::RowNumber
            | WindowFunc::Rank
            | WindowFunc::DenseRank
            | WindowFunc::PercentRank
            | WindowFunc::CumeDist => {
                if !args.is_empty() {
                    return Err(invalid(format!("{func_name}() takes 0 arguments")));
                }
            }
            WindowFunc::Ntile | WindowFunc::FirstValue | WindowFunc::LastValue => {
                if args.len() != 1 {
                    return Err(invalid(format!("{func_name}() takes 1 argument")));
                }
            }
            WindowFunc::NthValue => {
                if args.len() != 2 {
                    return Err(invalid("NTH_VALUE() takes 2 arguments"));
                }
            }
            WindowFunc::Lag | WindowFunc::Lead => {
                if args.is_empty() || args.len() > 3 {
                    return Err(invalid(format!("{func_name}() takes 1 to 3 arguments")));
                }
            }
            WindowFunc::Agg(AggFunc::Count) => {
                if args.len() > 1 {
                    return Err(invalid("COUNT() takes 0 or 1 arguments"));
                }
            }
            WindowFunc::Agg(_) => {
                if args.len() != 1 {
                    return Err(invalid(format!("{func_name}() takes 1 argument")));
                }
            }
        }

        let prev_in_window = self.in_window;
        self.in_window = true;
        let bound_res = (|| -> Result<TypedExpr> {
            let mut bound_args = Vec::with_capacity(args.len());
            for a in args {
                bound_args.push(self.bind_expr_inner(a, params)?);
            }
            if let WindowFunc::Agg(f) = win_func {
                self.validate_agg_operand(f, bound_args.first_mut(), params)?;
            }
            if matches!(win_func, WindowFunc::Ntile)
                && let Some(a0) = bound_args.first_mut()
            {
                param_as(a0, DataType::Int64, params);
            }
            if matches!(win_func, WindowFunc::NthValue)
                && let Some(a1) = bound_args.get_mut(1)
            {
                param_as(a1, DataType::Int64, params);
            }
            if matches!(win_func, WindowFunc::Lag | WindowFunc::Lead) {
                if let Some(a1) = bound_args.get_mut(1) {
                    param_as(a1, DataType::Int64, params);
                }
                if bound_args.len() == 3 {
                    let (left, right) = bound_args.split_at_mut(2);
                    propagate_binary_param_types(&mut left[0], &mut right[0], params);
                }
            }
            let bound_filter = filter
                .map(|f| self.bind_condition(f, "FILTER", params))
                .transpose()?;
            let resolved = self.resolve_window_over(over)?;
            let mut partition_by = Vec::with_capacity(resolved.partition_by.len());
            for p in &resolved.partition_by {
                partition_by.push(self.bind_expr_inner(p, params)?);
            }
            let mut order_by = Vec::with_capacity(resolved.order_by.len());
            for (oe, ord) in &resolved.order_by {
                let be = self.bind_expr_inner(oe, params)?;
                if self.mode == BindMode::Strict
                    && be.describe_data_type().is_some_and(|dt| !dt.is_orderable())
                {
                    return Err(invalid("ORDER BY on Json"));
                }
                order_by.push(BoundWindowOrder {
                    expr: be,
                    order: *ord,
                });
            }
            let frame = resolved
                .frame
                .as_ref()
                .map(|f| self.bind_window_frame(f, &order_by, params))
                .transpose()?;
            let ty = match win_func {
                WindowFunc::RowNumber
                | WindowFunc::Rank
                | WindowFunc::DenseRank
                | WindowFunc::Ntile => ExprType::Known(DataType::Int64),
                WindowFunc::PercentRank | WindowFunc::CumeDist => {
                    ExprType::Known(DataType::Float64)
                }
                WindowFunc::FirstValue | WindowFunc::LastValue | WindowFunc::NthValue => {
                    bound_args[0].expr_type()
                }
                WindowFunc::Lag | WindowFunc::Lead => {
                    if let Some(def) = bound_args.get(2) {
                        rizzdb_core::select_common_type_opt([
                            bound_args[0].describe_data_type(),
                            def.describe_data_type(),
                        ])
                        .map_or(bound_args[0].expr_type(), ExprType::Known)
                    } else {
                        bound_args[0].expr_type()
                    }
                }
                WindowFunc::Agg(f) => ExprType::Known(agg_output_type(
                    f,
                    bound_args.first().and_then(TypedExpr::describe_data_type),
                )),
            };
            Ok(TypedExpr::Window {
                func: win_func,
                args: bound_args,
                filter: bound_filter.map(Box::new),
                over: Box::new(BoundWindowSpec {
                    partition_by,
                    order_by,
                    frame,
                }),
                ty,
            })
        })();
        self.in_window = prev_in_window;
        bound_res
    }

    pub(super) fn resolve_window_over(&self, over: &SqlWindowOver) -> Result<SqlWindowSpec> {
        let mut visiting = rizzdb_core::FxSet::new();
        let budget = rizzdb_core::DepthBudget::new(crate::Limit::Windows.max());
        match over {
            SqlWindowOver::Named(name) => self.resolve_named_window(name, &mut visiting, budget),
            SqlWindowOver::Inline(spec) => self.merge_window_spec(spec, &mut visiting, budget),
        }
    }

    pub(super) fn resolve_named_window<'b>(
        &'b self,
        name: &'b str,
        visiting: &mut rizzdb_core::FxSet<&'b str>,
        budget: rizzdb_core::DepthBudget,
    ) -> Result<SqlWindowSpec> {
        if !visiting.insert(name) {
            return Err(invalid(format!(
                "circular reference in WINDOW definition {name:?}"
            )));
        }
        let Some(next) = budget.try_enter() else {
            visiting.remove(name);
            crate::Limit::Windows.check(usize::MAX, || "WINDOW inheritance".into())?;
            unreachable!("Limit::Windows.check rejects usize::MAX");
        };
        crate::Limit::Windows.check(visiting.len(), || "WINDOW inheritance".into())?;
        let Some(spec) = self.window_defs.get(name) else {
            visiting.remove(name);
            return Err(invalid(format!("window {name:?} does not exist")));
        };
        let res = self.merge_window_spec(spec, visiting, next);
        visiting.remove(name);
        res
    }

    pub(super) fn merge_window_spec<'b>(
        &'b self,
        spec: &'b SqlWindowSpec,
        visiting: &mut rizzdb_core::FxSet<&'b str>,
        budget: rizzdb_core::DepthBudget,
    ) -> Result<SqlWindowSpec> {
        let Some(base_name) = &spec.base_window else {
            return Ok(spec.clone());
        };
        let base = self.resolve_named_window(base_name, visiting, budget)?;
        if base.frame.is_some() {
            return Err(invalid(format!(
                "cannot copy window {base_name:?} because it has a frame clause"
            )));
        }
        if !spec.partition_by.is_empty() {
            return Err(invalid(format!(
                "cannot override PARTITION BY clause of window {base_name:?}"
            )));
        }
        if !base.order_by.is_empty() && !spec.order_by.is_empty() {
            return Err(invalid(format!(
                "cannot override ORDER BY clause of window {base_name:?}"
            )));
        }
        Ok(SqlWindowSpec {
            base_window: None,
            partition_by: base.partition_by,
            order_by: if spec.order_by.is_empty() {
                base.order_by
            } else {
                spec.order_by.clone()
            },
            frame: spec.frame.clone(),
        })
    }

    pub(super) fn bind_window_frame(
        &mut self,
        frame: &SqlWindowFrame,
        order_by: &[BoundWindowOrder],
        params: &mut [Option<DataType>],
    ) -> Result<WindowFrame> {
        let mut bind_bound = |b: &SqlWindowFrameBound| -> Result<WindowFrameBound> {
            Ok(match b {
                SqlWindowFrameBound::UnboundedPreceding => WindowFrameBound::UnboundedPreceding,
                SqlWindowFrameBound::CurrentRow => WindowFrameBound::CurrentRow,
                SqlWindowFrameBound::UnboundedFollowing => WindowFrameBound::UnboundedFollowing,
                SqlWindowFrameBound::Preceding(e) => {
                    let mut be = self.bind_expr_inner(e, params)?;
                    if matches!(
                        frame.units,
                        WindowFrameUnits::Rows | WindowFrameUnits::Groups
                    ) {
                        param_as(&mut be, DataType::Int64, params);
                    } else if order_by
                        .first()
                        .and_then(|o| o.expr.describe_data_type())
                        .is_some_and(DataType::is_temporal)
                    {
                        param_as(&mut be, DataType::Text, params);
                    } else if let Some(ord_dt) =
                        order_by.first().and_then(|o| o.expr.describe_data_type())
                    {
                        param_as(&mut be, ord_dt, params);
                    }
                    WindowFrameBound::Preceding(Box::new(be))
                }
                SqlWindowFrameBound::Following(e) => {
                    let mut be = self.bind_expr_inner(e, params)?;
                    if matches!(
                        frame.units,
                        WindowFrameUnits::Rows | WindowFrameUnits::Groups
                    ) {
                        param_as(&mut be, DataType::Int64, params);
                    } else if order_by
                        .first()
                        .and_then(|o| o.expr.describe_data_type())
                        .is_some_and(DataType::is_temporal)
                    {
                        param_as(&mut be, DataType::Text, params);
                    } else if let Some(ord_dt) =
                        order_by.first().and_then(|o| o.expr.describe_data_type())
                    {
                        param_as(&mut be, ord_dt, params);
                    }
                    WindowFrameBound::Following(Box::new(be))
                }
            })
        };
        let start = bind_bound(&frame.start)?;
        let end = bind_bound(&frame.end)?;
        if matches!(start, WindowFrameBound::UnboundedFollowing) {
            return Err(invalid("frame start cannot be UNBOUNDED FOLLOWING"));
        }
        if matches!(end, WindowFrameBound::UnboundedPreceding) {
            return Err(invalid("frame end cannot be UNBOUNDED PRECEDING"));
        }
        if matches!(
            (&start, &end),
            (WindowFrameBound::CurrentRow, WindowFrameBound::Preceding(_))
                | (
                    WindowFrameBound::Following(_),
                    WindowFrameBound::Preceding(_) | WindowFrameBound::CurrentRow
                )
        ) {
            return Err(invalid(
                "frame starting from FOLLOWING or CURRENT ROW cannot end before start",
            ));
        }
        let has_offset = matches!(
            start,
            WindowFrameBound::Preceding(_) | WindowFrameBound::Following(_)
        ) || matches!(
            end,
            WindowFrameBound::Preceding(_) | WindowFrameBound::Following(_)
        );
        if has_offset && frame.units == WindowFrameUnits::Range && order_by.len() != 1 {
            return Err(invalid(
                "RANGE with offset PRECEDING/FOLLOWING requires precisely one ORDER BY column",
            ));
        }
        if frame.units == WindowFrameUnits::Groups && order_by.is_empty() {
            return Err(invalid("GROUPS mode requires an ORDER BY clause"));
        }
        Ok(WindowFrame {
            units: frame.units,
            start,
            end,
        })
    }

    #[inline(never)]
    pub(super) fn bind_exists_expr(
        &mut self,
        subquery: &SelectStmt,
        negated: bool,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let bound_sub = Box::new(self.bind_select(subquery, params)?);
        Ok(TypedExpr::Exists {
            subquery: bound_sub,
            negated,
        })
    }

    #[inline(never)]
    pub(super) fn bind_scalar_subquery_expr(
        &mut self,
        subquery: &SelectStmt,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let bound_sub = Box::new(self.bind_select(subquery, params)?);
        if bound_sub.output_schema.len() != 1 {
            return Err(invalid(format!(
                "subquery must return only one column (returned {})",
                bound_sub.output_schema.len()
            )));
        }
        let ty = bound_sub
            .output_schema
            .first()
            .map_or(ExprType::Unknown, |(_, dt)| ExprType::Known(*dt));
        Ok(TypedExpr::ScalarSubquery {
            subquery: bound_sub,
            ty,
        })
    }

    #[inline(never)]
    pub(super) fn bind_array_subquery_expr(
        &mut self,
        subquery: &SelectStmt,
        params: &mut [Option<DataType>],
    ) -> Result<TypedExpr> {
        let bound_sub = Box::new(self.bind_select(subquery, params)?);
        if bound_sub.output_schema.len() != 1 {
            return Err(invalid(format!(
                "subquery must return only one column (returned {})",
                bound_sub.output_schema.len()
            )));
        }
        let ty = bound_sub
            .output_schema
            .first()
            .and_then(|(_, dt)| DataType::array_of(*dt))
            .unwrap_or(DataType::Array(rizzdb_core::ArrayElemType::Text));
        Ok(TypedExpr::ArraySubquery {
            subquery: bound_sub,
            ty,
        })
    }
}

fn finish_concat_op(
    lhs: TypedExpr,
    rhs: TypedExpr,
    params: &mut [Option<DataType>],
    catalog: &dyn CatalogLookup,
) -> Result<TypedExpr> {
    let mut bound_args = vec![lhs, rhs];
    let ldt = bound_args[0].data_type();
    let rdt = bound_args[1].data_type();
    if ldt == Some(DataType::Json) || rdt == Some(DataType::Json) {
        if is_untyped_text_literal(&bound_args[0]) {
            coerce_untyped_literal_to(&mut bound_args[0], DataType::Json, catalog)?;
        } else if matches!(bound_args[0], TypedExpr::Param { .. }) {
            param_as(&mut bound_args[0], DataType::Json, params);
        }
        if is_untyped_text_literal(&bound_args[1]) {
            coerce_untyped_literal_to(&mut bound_args[1], DataType::Json, catalog)?;
        } else if matches!(bound_args[1], TypedExpr::Param { .. }) {
            param_as(&mut bound_args[1], DataType::Json, params);
        }
        for arg in &bound_args {
            if !matches!(arg, TypedExpr::Literal(Value::Null, _))
                && let Some(dt) = arg.data_type()
                && dt != DataType::Json
            {
                return Err(Error::query_error(
                    rizzdb_core::QueryErrorKind::UndefinedFunction,
                    format!(
                        "operator does not exist: {} || {}",
                        bound_args[0]
                            .data_type()
                            .map_or("unknown", DataType::pg_type_name),
                        bound_args[1]
                            .data_type()
                            .map_or("unknown", DataType::pg_type_name),
                    ),
                ));
            }
        }
        return Ok(TypedExpr::Func {
            name: "JSONB_CONCAT".to_owned(),
            args: bound_args,
            ty: ExprType::Known(DataType::Json),
        });
    }
    let l_arr = ldt.and_then(DataType::array_elem);
    let r_arr = rdt.and_then(DataType::array_elem);
    let effective = if l_arr.is_some() || r_arr.is_some() {
        match (l_arr, r_arr) {
            (Some(e1), Some(e2)) => {
                if e1.common_type(e2).is_none() {
                    return Err(Error::query_error(
                        rizzdb_core::QueryErrorKind::UndefinedFunction,
                        format!(
                            "operator does not exist: {} || {}",
                            ldt.expect("arr").pg_type_name(),
                            rdt.expect("arr").pg_type_name()
                        ),
                    ));
                }
                "ARRAY_CAT"
            }
            (Some(e), None) => {
                if is_untyped_text_literal(&bound_args[1]) {
                    coerce_untyped_literal_to(&mut bound_args[1], e, catalog)?;
                } else if matches!(bound_args[1], TypedExpr::Param { .. }) {
                    param_as(&mut bound_args[1], e, params);
                } else if !matches!(bound_args[1], TypedExpr::Literal(Value::Null, _))
                    && let Some(s) = bound_args[1].data_type()
                {
                    if e.common_type(s).is_none() {
                        return Err(Error::query_error(
                            rizzdb_core::QueryErrorKind::UndefinedFunction,
                            format!(
                                "operator does not exist: {} || {}",
                                ldt.expect("arr").pg_type_name(),
                                s.pg_type_name()
                            ),
                        ));
                    }
                    narrow_int_literal_to_elem(&mut bound_args[1], e);
                }
                "ARRAY_APPEND"
            }
            (None, Some(e)) => {
                if is_untyped_text_literal(&bound_args[0]) {
                    coerce_untyped_literal_to(&mut bound_args[0], e, catalog)?;
                } else if matches!(bound_args[0], TypedExpr::Param { .. }) {
                    param_as(&mut bound_args[0], e, params);
                } else if !matches!(bound_args[0], TypedExpr::Literal(Value::Null, _))
                    && let Some(s) = bound_args[0].data_type()
                {
                    if e.common_type(s).is_none() {
                        return Err(Error::query_error(
                            rizzdb_core::QueryErrorKind::UndefinedFunction,
                            format!(
                                "operator does not exist: {} || {}",
                                s.pg_type_name(),
                                rdt.expect("arr").pg_type_name()
                            ),
                        ));
                    }
                    narrow_int_literal_to_elem(&mut bound_args[0], e);
                }
                "ARRAY_PREPEND"
            }
            (None, None) => unreachable!(),
        }
    } else {
        "CONCAT_OP"
    };
    let ty = TypedExpr::infer_func_type(effective, &bound_args);
    Ok(TypedExpr::Func {
        name: effective.to_owned(),
        args: bound_args,
        ty,
    })
}

fn finish_contains_op(
    is_contains: bool,
    lhs: TypedExpr,
    rhs: TypedExpr,
    params: &mut [Option<DataType>],
    catalog: &dyn CatalogLookup,
) -> Result<TypedExpr> {
    let mut bound_args = vec![lhs, rhs];
    let ldt = bound_args[0].data_type();
    let rdt = bound_args[1].data_type();
    let op_str = if is_contains { "@>" } else { "<@" };
    if ldt == Some(DataType::Json) || rdt == Some(DataType::Json) {
        if is_untyped_text_literal(&bound_args[0]) {
            coerce_untyped_literal_to(&mut bound_args[0], DataType::Json, catalog)?;
        } else if matches!(bound_args[0], TypedExpr::Param { .. }) {
            param_as(&mut bound_args[0], DataType::Json, params);
        }
        if is_untyped_text_literal(&bound_args[1]) {
            coerce_untyped_literal_to(&mut bound_args[1], DataType::Json, catalog)?;
        } else if matches!(bound_args[1], TypedExpr::Param { .. }) {
            param_as(&mut bound_args[1], DataType::Json, params);
        }
        for arg in &bound_args {
            if !matches!(arg, TypedExpr::Literal(Value::Null, _))
                && let Some(dt) = arg.data_type()
                && dt != DataType::Json
            {
                return Err(Error::query_error(
                    rizzdb_core::QueryErrorKind::UndefinedFunction,
                    format!(
                        "operator does not exist: {} {op_str} {}",
                        bound_args[0]
                            .data_type()
                            .map_or("unknown", DataType::pg_type_name),
                        bound_args[1]
                            .data_type()
                            .map_or("unknown", DataType::pg_type_name),
                    ),
                ));
            }
        }
        let name = if is_contains {
            "JSONB_CONTAINS"
        } else {
            "JSONB_CONTAINED"
        };
        return Ok(TypedExpr::Func {
            name: name.to_owned(),
            args: bound_args,
            ty: ExprType::Known(DataType::Bool),
        });
    }
    let arr_dt = match (ldt, rdt) {
        (Some(d @ DataType::Array(_)), _) | (_, Some(d @ DataType::Array(_))) => Some(d),
        _ => None,
    };
    if let Some(arr_dt) = arr_dt {
        if is_untyped_text_literal(&bound_args[0]) {
            coerce_untyped_literal_to(&mut bound_args[0], arr_dt, catalog)?;
        } else if matches!(bound_args[0], TypedExpr::Param { .. }) {
            param_as(&mut bound_args[0], arr_dt, params);
        }
        if is_untyped_text_literal(&bound_args[1]) {
            coerce_untyped_literal_to(&mut bound_args[1], arr_dt, catalog)?;
        } else if matches!(bound_args[1], TypedExpr::Param { .. }) {
            param_as(&mut bound_args[1], arr_dt, params);
        }
        let l_elem = bound_args[0].data_type().and_then(DataType::array_elem);
        let r_elem = bound_args[1].data_type().and_then(DataType::array_elem);
        if let (Some(e1), Some(e2)) = (l_elem, r_elem)
            && e1.common_type(e2).is_none()
        {
            return Err(Error::query_error(
                rizzdb_core::QueryErrorKind::UndefinedFunction,
                format!(
                    "operator does not exist: {} {op_str} {}",
                    bound_args[0]
                        .data_type()
                        .map_or("unknown", DataType::pg_type_name),
                    bound_args[1]
                        .data_type()
                        .map_or("unknown", DataType::pg_type_name),
                ),
            ));
        }
        let name = if is_contains {
            "ARRAY_CONTAINS"
        } else {
            "ARRAY_CONTAINED"
        };
        return Ok(TypedExpr::Func {
            name: name.to_owned(),
            args: bound_args,
            ty: ExprType::Known(DataType::Bool),
        });
    }
    Err(Error::query_error(
        rizzdb_core::QueryErrorKind::UndefinedFunction,
        format!(
            "operator does not exist: {} {op_str} {}",
            ldt.map_or("unknown", DataType::pg_type_name),
            rdt.map_or("unknown", DataType::pg_type_name),
        ),
    ))
}
