//! `SELECT`, `WITH`, set-operation, `FROM`/`JOIN`, and table-reference parsing.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use super::*;

#[derive(Default)]
struct LimitOffsetClause {
    limit: Option<usize>,
    limit_expr: Option<Box<SqlExpr>>,
    offset: Option<usize>,
    offset_expr: Option<Box<SqlExpr>>,
    fetch_with_ties: bool,
    seen_limit: bool,
    seen_offset: bool,
}

impl<'a> Parser<'a> {
    pub(super) fn parse_select(&mut self) -> Result<SelectStmt> {
        Ok(*self.parse_select_boxed()?)
    }

    pub(super) fn parse_select_boxed(&mut self) -> Result<Box<SelectStmt>> {
        let prev_max = self.select_max_height;
        self.select_max_height = 1;
        let res = self.with_depth(Self::parse_select_inner);
        let sub_h = self.select_max_height.saturating_add(1);
        self.select_max_height = prev_max.max(sub_h);
        if res.is_ok() {
            self.check_height(sub_h)?;
        }
        res
    }

    pub(super) fn parse_with_clause(&mut self) -> Result<(Vec<CteDef>, bool)> {
        let mut ctes = Vec::new();
        let recursive = self.eat_kw("RECURSIVE");
        loop {
            self.total_ctes += 1;
            Limit::Ctes.check(self.total_ctes, || "query".into())?;
            let name = self.parse_ident()?;
            let columns = if self.consume_if(&Token::LParen) {
                let mut cols = Vec::new();
                loop {
                    cols.push(self.parse_ident()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                Some(cols)
            } else {
                None
            };
            self.expect_kw("AS")?;
            // Optional PostgreSQL CTE materialization hint (`[NOT] MATERIALIZED`).
            let materialized = if self.eat_kw("NOT") {
                self.expect_kw("MATERIALIZED")?;
                crate::ir::CteMaterialized::NotMaterialized
            } else if self.eat_kw("MATERIALIZED") {
                crate::ir::CteMaterialized::Materialized
            } else {
                crate::ir::CteMaterialized::Default
            };
            self.expect(&Token::LParen)?;
            let query = self.parse_select()?;
            self.expect(&Token::RParen)?;
            ctes.push(CteDef {
                name,
                columns,
                materialized,
                query,
            });
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        Ok((ctes, recursive))
    }

    pub(super) fn parse_select_inner(&mut self) -> Result<Box<SelectStmt>> {
        let (ctes, recursive) = if self.eat_kw("WITH") {
            self.parse_with_clause()?
        } else {
            (Vec::new(), false)
        };
        self.parse_select_after_with(ctes, recursive)
    }

    pub(super) fn parse_select_after_with(
        &mut self,
        ctes: Vec<CteDef>,
        recursive: bool,
    ) -> Result<Box<SelectStmt>> {
        let mut first: Box<SelectStmt> = if self.consume_if(&Token::LParen) {
            let inner = self.parse_select_boxed()?;
            self.expect(&Token::RParen)?;
            inner
        } else {
            self.parse_select_branch()?
        };
        self.parse_set_op_chain(&mut first)?;
        if !ctes.is_empty() {
            if !first.ctes.is_empty() {
                *first = wrap_as_derived(*first);
            }
            first.ctes = ctes;
            first.recursive = recursive;
        }
        let order_by = self.parse_order_by_clause()?;
        let lim = self.parse_limit_offset_clauses()?;
        let locking = self.parse_locking_clauses()?;
        self.merge_outer_select_modifiers(&mut first, order_by, lim, locking)?;
        Ok(first)
    }

    fn parse_set_op_chain(&mut self, first: &mut Box<SelectStmt>) -> Result<()> {
        let mut chain: Vec<(SetOp, bool, SelectStmt)> = Vec::new();
        loop {
            let op = if self.eat_kw("UNION") {
                SetOp::Union
            } else if self.eat_kw("INTERSECT") {
                SetOp::Intersect
            } else if self.eat_kw("EXCEPT") {
                SetOp::Except
            } else {
                break;
            };
            let all = self.eat_kw("ALL");
            if !all {
                let _ = self.eat_kw("DISTINCT");
            }
            let rhs = if self.consume_if(&Token::LParen) {
                let inner = self.parse_select_boxed()?;
                self.expect(&Token::RParen)?;
                *inner
            } else {
                *self.parse_select_branch()?
            };
            chain.push((op, all, rhs));
        }
        if chain.is_empty() {
            return Ok(());
        }
        // Fold INTERSECT tighter than UNION/EXCEPT iteratively (no extra recursion depth).
        let mut out: Vec<(SetOp, bool, SelectStmt)> = Vec::with_capacity(chain.len());
        for (op, all, rhs) in chain {
            if op == SetOp::Intersect
                && let Some((_, _, last_rhs)) = out.last_mut()
            {
                if has_branch_modifiers(last_rhs) {
                    let prev = core::mem::replace(last_rhs, wrap_as_derived_placeholder());
                    *last_rhs = wrap_as_derived(prev);
                }
                last_rhs.unions.push((SetOp::Intersect, all, rhs));
                continue;
            }
            if out.is_empty() && has_branch_modifiers(first) {
                let prev = core::mem::replace(&mut **first, wrap_as_derived_placeholder());
                **first = wrap_as_derived(prev);
            }
            out.push((op, all, rhs));
        }
        first.unions.extend(out);
        Ok(())
    }

    fn parse_order_by_clause(&mut self) -> Result<Vec<OrderItem>> {
        let mut order_by = Vec::new();
        if !self.eat_kw("ORDER") {
            return Ok(order_by);
        }
        self.expect_kw("BY")?;
        loop {
            let expr = self.parse_expr()?;
            let target = self.classify_order_target(expr)?;
            let is_desc = if self.eat_kw("DESC") {
                true
            } else {
                let _ = self.eat_kw("ASC");
                false
            };
            let nulls_first = if self.eat_kw("NULLS") {
                if self.eat_kw("FIRST") {
                    true
                } else if self.eat_kw("LAST") {
                    false
                } else {
                    return Err(self.err("expected FIRST or LAST after NULLS"));
                }
            } else {
                // PostgreSQL default: ASC -> NULLS LAST, DESC -> NULLS FIRST.
                is_desc
            };
            order_by.push(OrderItem {
                target,
                order: Order::new(is_desc, nulls_first),
            });
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        Ok(order_by)
    }

    fn classify_order_target(&self, expr: SqlExpr) -> Result<OrderTarget> {
        match &expr {
            SqlExpr::Column(col) => Ok(OrderTarget::Col(col.clone())),
            SqlExpr::Literal(v) if v.as_i64().is_some() => {
                let n = v.as_i64().expect("checked");
                if n < 1 {
                    return Err(self.err_kind(
                        rizzdb_core::QueryErrorKind::InvalidColumnReference,
                        format!("ORDER BY position {n} is not in select list"),
                    ));
                }
                let pos = usize::try_from(n).map_err(|_| {
                    self.err_kind(
                        rizzdb_core::QueryErrorKind::InvalidColumnReference,
                        "ORDER BY position out of range",
                    )
                })?;
                Ok(OrderTarget::Ordinal(pos))
            }
            SqlExpr::Agg {
                func,
                arg: None,
                delim: None,
                filter: None,
                order_by: None,
            } => Ok(OrderTarget::Agg {
                func: *func,
                col: None,
            }),
            SqlExpr::Agg {
                func,
                arg: Some(inner),
                delim: None,
                filter: None,
                order_by: None,
            } if matches!(inner.as_ref(), SqlExpr::Column(_)) => {
                let SqlExpr::Column(col) = inner.as_ref() else {
                    unreachable!();
                };
                Ok(OrderTarget::Agg {
                    func: *func,
                    col: Some(col.clone()),
                })
            }
            _ => Ok(OrderTarget::Expr(expr)),
        }
    }

    fn parse_limit_offset_clauses(&mut self) -> Result<LimitOffsetClause> {
        let mut clause = LimitOffsetClause::default();
        loop {
            if self.eat_kw("LIMIT") {
                if clause.seen_limit {
                    return Err(self.err("multiple LIMIT clauses are not allowed"));
                }
                clause.seen_limit = true;
                if self.eat_kw("ALL") {
                    clause.limit = None;
                    clause.limit_expr = None;
                } else {
                    let (val, expr) = self.parse_non_negative_count(
                        rizzdb_core::QueryErrorKind::InvalidRowCountInLimitClause,
                        "LIMIT must not be negative",
                    )?;
                    clause.limit = val;
                    clause.limit_expr = expr;
                }
            } else if self.eat_kw("FETCH") {
                if clause.seen_limit {
                    return Err(self.err("multiple LIMIT clauses are not allowed"));
                }
                clause.seen_limit = true;
                let (fl, fle, ties) = self.parse_fetch_clause()?;
                clause.limit = fl;
                clause.limit_expr = fle;
                clause.fetch_with_ties = ties;
            } else if self.eat_kw("OFFSET") {
                if clause.seen_offset {
                    return Err(self.err("multiple OFFSET clauses are not allowed"));
                }
                clause.seen_offset = true;
                self.skip_leading_plus_before_number();
                let (val, expr) = self.parse_non_negative_count(
                    rizzdb_core::QueryErrorKind::InvalidRowCountInResultOffsetClause,
                    "OFFSET must not be negative",
                )?;
                clause.offset = val;
                clause.offset_expr = expr;
                let _ = self.eat_kw("ROW") || self.eat_kw("ROWS");
            } else {
                break;
            }
        }
        Ok(clause)
    }

    fn parse_non_negative_count(
        &mut self,
        neg_kind: rizzdb_core::QueryErrorKind,
        neg_msg: &str,
    ) -> Result<(Option<usize>, Option<Box<SqlExpr>>)> {
        match self.parse_expr()? {
            SqlExpr::Literal(ref v) if v.as_i64().is_some() => {
                let n = v.as_i64().expect("checked");
                let count = usize::try_from(n).map_err(|_| self.err_kind(neg_kind, neg_msg))?;
                Ok((Some(count), None))
            }
            SqlExpr::Literal(Value::Null) => Ok((None, None)),
            other => Ok((None, Some(Box::new(other)))),
        }
    }

    fn parse_locking_clauses(&mut self) -> Result<Vec<LockClause>> {
        let mut locking = Vec::new();
        while self.eat_kw("FOR") {
            let mode = if self.eat_kw("UPDATE") {
                rizzdb_core::LockMode::Update
            } else if self.eat_kw("SHARE") {
                rizzdb_core::LockMode::Share
            } else if self.eat_kw("NO") {
                self.expect_kw("KEY")?;
                self.expect_kw("UPDATE")?;
                rizzdb_core::LockMode::NoKeyUpdate
            } else if self.eat_kw("KEY") {
                self.expect_kw("SHARE")?;
                rizzdb_core::LockMode::KeyShare
            } else {
                return Err(
                    self.err("expected UPDATE, NO KEY UPDATE, SHARE, or KEY SHARE after FOR")
                );
            };
            let mut of_tables = Vec::new();
            if self.eat_kw("OF") {
                loop {
                    of_tables.push(self.parse_ident()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
            }
            let wait = if self.eat_kw("NOWAIT") {
                rizzdb_core::LockWait::NoWait
            } else if self.eat_kw("SKIP") {
                self.expect_kw("LOCKED")?;
                rizzdb_core::LockWait::SkipLocked
            } else {
                rizzdb_core::LockWait::Wait
            };
            locking.push(LockClause {
                mode,
                wait,
                of_tables,
            });
        }
        Ok(locking)
    }

    fn merge_outer_select_modifiers(
        &self,
        first: &mut Box<SelectStmt>,
        order_by: Vec<OrderItem>,
        lim: LimitOffsetClause,
        locking: Vec<LockClause>,
    ) -> Result<()> {
        let has_outer_mods = !order_by.is_empty()
            || lim.limit.is_some()
            || lim.offset.is_some()
            || lim.limit_expr.is_some()
            || lim.offset_expr.is_some()
            || lim.fetch_with_ties
            || !locking.is_empty();
        // Preserve PG `insertSelectOptions` semantics: merge non-conflicting outer ORDER BY /
        // LIMIT / OFFSET / FETCH / locking clauses directly onto a parenthesized inner query so
        // `(SELECT ... ORDER BY ... OFFSET n) FETCH FIRST m ROWS WITH TIES` and
        // `(SELECT ... ORDER BY ... FETCH FIRST m ROWS WITH TIES) OFFSET n` share the same
        // ordering and limit/offset stage; wrap in a derived table only when clauses conflict.
        let inner_has_limit =
            first.limit.is_some() || first.limit_expr.is_some() || first.fetch_with_ties;
        let inner_has_offset = first.offset.is_some() || first.offset_expr.is_some();
        let conflicts_with_inner = (!first.order_by.is_empty() && !order_by.is_empty())
            || (inner_has_limit && lim.seen_limit)
            || (inner_has_offset && lim.seen_offset);
        if has_outer_mods && conflicts_with_inner {
            let outer_ctes = core::mem::take(&mut first.ctes);
            let outer_rec = core::mem::replace(&mut first.recursive, false);
            let prev = core::mem::replace(&mut **first, wrap_as_derived_placeholder());
            **first = wrap_as_derived(prev);
            first.ctes = outer_ctes;
            first.recursive = outer_rec;
        }
        if !order_by.is_empty() {
            first.order_by = order_by;
        }
        if lim.limit.is_some() {
            first.limit = lim.limit;
        }
        if lim.offset.is_some() {
            first.offset = lim.offset;
        }
        if lim.limit_expr.is_some() {
            first.limit_expr = lim.limit_expr;
        }
        if lim.offset_expr.is_some() {
            first.offset_expr = lim.offset_expr;
        }
        if lim.fetch_with_ties {
            first.fetch_with_ties = true;
        }
        if !locking.is_empty() {
            first.locking.extend(locking);
        }
        if first.fetch_with_ties && first.order_by.is_empty() {
            return Err(self.err("WITH TIES cannot be specified without ORDER BY clause"));
        }
        if first.fetch_with_ties
            && first
                .locking
                .iter()
                .any(|l| l.wait == rizzdb_core::LockWait::SkipLocked)
        {
            return Err(self.err("SKIP LOCKED and WITH TIES options cannot be used together"));
        }
        Ok(())
    }

    fn skip_leading_plus_before_number(&mut self) {
        if self.peek() == Some(&Token::Plus)
            && matches!(
                self.peek_next(),
                Some(Token::Int(_) | Token::Float(_) | Token::Decimal(_))
            )
        {
            self.bump();
        }
    }

    fn parse_fetch_clause(&mut self) -> Result<(Option<usize>, Option<Box<SqlExpr>>, bool)> {
        if !self.eat_kw("FIRST") && !self.eat_kw("NEXT") {
            return Err(self.err("expected FIRST or NEXT after FETCH"));
        }
        let omitted_count = (self.is_kw("ROW") || self.is_kw("ROWS"))
            && (self.peek_next_is_kw("ONLY") || self.peek_next_is_kw("WITH"));
        let count_expr = if omitted_count {
            None
        } else {
            self.skip_leading_plus_before_number();
            Some(self.parse_unary()?)
        };
        if !self.eat_kw("ROW") && !self.eat_kw("ROWS") {
            return Err(self.err("expected ROW or ROWS in FETCH clause"));
        }
        let with_ties = if self.eat_kw("ONLY") {
            false
        } else if self.eat_kw("WITH") {
            self.expect_kw("TIES")?;
            true
        } else {
            return Err(self.err("expected ONLY or WITH TIES in FETCH clause"));
        };
        let Some(expr) = count_expr else {
            return Ok((Some(1), None, with_ties));
        };
        match expr {
            SqlExpr::Literal(Value::Null) => {
                if with_ties {
                    Err(self.err_kind(
                        rizzdb_core::QueryErrorKind::InvalidRowCountInLimitClause,
                        "row count cannot be null in FETCH FIRST ... WITH TIES clause",
                    ))
                } else {
                    Ok((None, None, false))
                }
            }
            SqlExpr::Literal(ref v) if v.as_i64().is_some() => {
                let n = v.as_i64().expect("checked");
                let count = usize::try_from(n).map_err(|_| {
                    self.err_kind(
                        rizzdb_core::QueryErrorKind::InvalidRowCountInLimitClause,
                        "LIMIT must not be negative",
                    )
                })?;
                Ok((Some(count), None, with_ties))
            }
            other => Ok((None, Some(Box::new(other)), with_ties)),
        }
    }

    pub(super) fn parse_select_branch(&mut self) -> Result<Box<SelectStmt>> {
        if self.eat_kw("VALUES") {
            let mut tuples: Vec<Vec<SqlExpr>> = Vec::new();
            loop {
                self.expect(&Token::LParen)?;
                let mut row = Vec::new();
                loop {
                    Limit::Columns.check(row.len() + 1, || "VALUES tuple".into())?;
                    row.push(self.parse_expr()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                tuples.push(row);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            if let Some(first) = tuples.first() {
                let expected = first.len();
                if tuples.iter().any(|r| r.len() != expected) {
                    return Err(self.err("VALUES lists must all be the same length"));
                }
            }
            let make_row_stmt = |row: Vec<SqlExpr>| SelectStmt {
                ctes: Vec::new(),
                recursive: false,
                distinct: false,
                distinct_on: Vec::new(),
                items: row
                    .into_iter()
                    .enumerate()
                    .map(|(i, expr)| SelectItem::Expr {
                        expr,
                        alias: Some(format!("column{}", i + 1)),
                    })
                    .collect(),
                from: None,
                joins: Vec::new(),
                filter: None,
                group_by: Vec::new(),
                having: None,
                windows: Vec::new(),
                order_by: Vec::new(),
                limit: None,
                offset: None,
                limit_expr: None,
                offset_expr: None,
                fetch_with_ties: false,
                unions: Vec::new(),
                locking: Vec::new(),
            };
            let mut iter = tuples.into_iter();
            let mut first = Box::new(make_row_stmt(
                iter.next().expect("at least one VALUES tuple"),
            ));
            for row in iter {
                first.unions.push((SetOp::Union, true, make_row_stmt(row)));
            }
            return Ok(first);
        }
        self.expect_kw("SELECT")?;
        let (distinct, distinct_on) = if self.eat_kw("DISTINCT") {
            if self.eat_kw("ON") {
                self.expect(&Token::LParen)?;
                if self.peek() == Some(&Token::RParen) {
                    return Err(self.err("DISTINCT ON requires at least one expression"));
                }
                let mut keys = Vec::new();
                loop {
                    Limit::Columns.check(keys.len() + 1, || "DISTINCT ON list".into())?;
                    keys.push(self.parse_expr()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                (false, keys)
            } else {
                (true, Vec::new())
            }
        } else {
            (false, Vec::new())
        };
        let mut items = Vec::new();
        loop {
            Limit::Columns.check(items.len() + 1, || "SELECT list".into())?;
            items.push(self.parse_select_item()?);
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        let (from, joins) = if self.eat_kw("FROM") {
            let (first, joins) = self.parse_from_list()?;
            (Some(first), joins)
        } else {
            (None, Vec::new())
        };

        let filter = if self.eat_kw("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };

        let mut group_by = Vec::new();
        if self.eat_kw("GROUP") {
            self.expect_kw("BY")?;
            loop {
                group_by.push(self.parse_expr()?);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
        }

        let having = if self.eat_kw("HAVING") {
            Some(self.parse_expr()?)
        } else {
            None
        };

        let windows = if self.eat_kw("WINDOW") {
            self.parse_window_clause()?
        } else {
            Vec::new()
        };

        Ok(Box::new(SelectStmt {
            ctes: Vec::new(),
            recursive: false,
            distinct,
            distinct_on,
            items,
            from,
            joins,
            filter,
            group_by,
            having,
            windows,
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_expr: None,
            offset_expr: None,
            fetch_with_ties: false,
            unions: Vec::new(),
            locking: Vec::new(),
        }))
    }

    pub(super) fn parse_select_item(&mut self) -> Result<SelectItem> {
        if self.consume_if(&Token::Star) {
            let span = self.spans.get(self.pos.saturating_sub(1)).copied();
            return Ok(SelectItem::Wildcard(span));
        }
        if matches!(self.peek(), Some(Token::Ident(_) | Token::QuotedIdent(_)))
            && self.peek_next() == Some(&Token::Dot)
            && self.tokens.get(self.pos + 2) == Some(&Token::Star)
        {
            let start = self.spans.get(self.pos).map(|(s, _)| *s);
            let qual = self.parse_ident()?;
            self.pos += 2; // consume `.` and `*`
            let end = self.spans.get(self.pos.saturating_sub(1)).map(|(_, e)| *e);
            return Ok(SelectItem::QualifiedWildcard(qual, start.zip(end)));
        }
        let expr = self.parse_expr()?;
        let alias = self.parse_optional_column_alias()?;
        match &expr {
            SqlExpr::Column(col) => Ok(SelectItem::Column {
                col: col.clone(),
                alias,
            }),
            SqlExpr::Agg {
                func,
                arg: None,
                delim: None,
                filter: None,
                order_by: None,
            } => Ok(SelectItem::Agg {
                func: *func,
                col: None,
                alias,
            }),
            SqlExpr::Agg {
                func,
                arg: Some(inner),
                delim: None,
                filter: None,
                order_by: None,
            } if matches!(inner.as_ref(), SqlExpr::Column(_)) => {
                let SqlExpr::Column(col) = inner.as_ref() else {
                    unreachable!();
                };
                Ok(SelectItem::Agg {
                    func: *func,
                    col: Some(col.clone()),
                    alias,
                })
            }
            _ => Ok(SelectItem::Expr { expr, alias }),
        }
    }

    pub(super) fn parse_optional_column_alias(&mut self) -> Result<Option<String>> {
        if self.eat_kw("AS") {
            return Ok(Some(self.parse_ident()?));
        }
        match self.peek() {
            Some(Token::QuotedIdent(_)) => Ok(Some(self.parse_ident()?)),
            Some(Token::Ident(s)) if !is_reserved_column_alias(s) => Ok(Some(self.parse_ident()?)),
            _ => Ok(None),
        }
    }

    pub(super) fn parse_from_list(&mut self) -> Result<(TableRef, Vec<JoinClause>)> {
        let first = self.parse_table_ref()?;
        let mut joins = Vec::new();
        loop {
            if self.peek() == Some(&Token::Comma) || self.peek_join_keyword() {
                Limit::Joins.check(joins.len() + 1, || "FROM clause".into())?;
            }
            if self.consume_if(&Token::Comma) {
                self.bump_nodes(1)?;
                let table = self.parse_table_ref()?;
                joins.push(JoinClause {
                    kind: JoinKind::Inner,
                    natural: false,
                    using: Vec::new(),
                    table,
                    on: None,
                });
                continue;
            }
            let natural = self.eat_kw("NATURAL");
            let mut is_cross = false;
            let kind = if self.eat_kw("INNER") {
                self.expect_kw("JOIN")?;
                Some(JoinKind::Inner)
            } else if self.eat_kw("JOIN") {
                Some(JoinKind::Inner)
            } else if self.eat_kw("LEFT") {
                if self.eat_kw("SEMI") {
                    self.expect_kw("JOIN")?;
                    Some(JoinKind::Semi)
                } else if self.eat_kw("ANTI") {
                    self.expect_kw("JOIN")?;
                    Some(JoinKind::Anti)
                } else {
                    let _ = self.eat_kw("OUTER");
                    self.expect_kw("JOIN")?;
                    Some(JoinKind::Left)
                }
            } else if self.eat_kw("RIGHT") {
                let _ = self.eat_kw("OUTER");
                self.expect_kw("JOIN")?;
                Some(JoinKind::Right)
            } else if self.eat_kw("FULL") {
                let _ = self.eat_kw("OUTER");
                self.expect_kw("JOIN")?;
                Some(JoinKind::Full)
            } else if self.eat_kw("CROSS") {
                if natural {
                    return Err(self.err("NATURAL CROSS JOIN is invalid SQL"));
                }
                self.expect_kw("JOIN")?;
                is_cross = true;
                Some(JoinKind::Inner)
            } else {
                if natural {
                    return Err(self.err("expected JOIN after NATURAL"));
                }
                None
            };
            let Some(kind) = kind else {
                break;
            };
            self.bump_nodes(1)?;
            let table = self.parse_table_ref()?;
            let mut using = Vec::new();
            let on = if self.eat_kw("ON") {
                if natural {
                    return Err(self.err("NATURAL JOIN cannot also specify an ON clause"));
                }
                if is_cross {
                    return Err(self.err("CROSS JOIN cannot specify an ON clause"));
                }
                Some(self.parse_expr()?)
            } else if self.eat_kw("USING") {
                if natural {
                    return Err(self.err("NATURAL JOIN cannot also specify a USING clause"));
                }
                if is_cross {
                    return Err(self.err("CROSS JOIN cannot specify a USING clause"));
                }
                self.expect(&Token::LParen)?;
                if self.peek() == Some(&Token::RParen) {
                    return Err(self.err("USING clause requires at least one column name"));
                }
                loop {
                    Limit::Columns.check(using.len() + 1, || "JOIN USING".into())?;
                    using.push(self.parse_ident()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                None
            } else {
                if !natural && !is_cross {
                    return Err(self.err("JOIN requires an ON or USING clause"));
                }
                None
            };
            joins.push(JoinClause {
                kind,
                natural,
                using,
                table,
                on,
            });
        }
        Ok((first, joins))
    }

    pub(super) fn parse_optional_table_alias(&mut self) -> Result<Option<String>> {
        if self.eat_kw("AS") {
            return Ok(Some(self.parse_ident()?));
        }
        match self.peek() {
            Some(Token::QuotedIdent(_)) => Ok(Some(self.parse_ident()?)),
            Some(Token::Ident(s)) if !is_reserved_table_alias(s) => Ok(Some(self.parse_ident()?)),
            _ => Ok(None),
        }
    }

    pub(super) fn parse_table_ref(&mut self) -> Result<TableRef> {
        let lateral = self.eat_kw("LATERAL");
        if self.consume_if(&Token::LParen) {
            let sub = self.parse_select()?;
            self.expect(&Token::RParen)?;
            let alias = self.parse_optional_table_alias()?;
            let mut column_aliases = Vec::new();
            if alias.is_some() && self.consume_if(&Token::LParen) {
                loop {
                    column_aliases.push(self.parse_ident()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
            }
            let name = alias
                .clone()
                .unwrap_or_else(|| format!("__derived_{}", self.pos));
            return Ok(TableRef {
                name: rizzdb_core::ParsedObjectName::unqualified(name),
                alias,
                subquery: Some(Box::new(sub)),
                table_func: None,
                with_ordinality: false,
                column_aliases,
                name_span: None,
                lateral,
            });
        }
        let name_start = self.spans.get(self.pos).map(|(s, _)| *s);
        let name = self.parse_object_name()?;
        let name_end = self.spans.get(self.pos.saturating_sub(1)).map(|(_, e)| *e);
        if self.consume_if(&Token::LParen) {
            let mut args = Vec::new();
            if self.peek() != Some(&Token::RParen) {
                loop {
                    args.push(self.parse_expr()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
            }
            self.expect(&Token::RParen)?;
            let with_ordinality = if self.eat_kw("WITH") {
                self.expect_kw("ORDINALITY")?;
                true
            } else {
                false
            };
            let alias = self.parse_optional_table_alias()?;
            let mut column_aliases = Vec::new();
            if alias.is_some() && self.consume_if(&Token::LParen) {
                loop {
                    column_aliases.push(self.parse_ident()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
            }
            let bare = name.name.as_str();
            let func_name = bare.to_ascii_uppercase();
            let tbl_name = alias.clone().unwrap_or_else(|| bare.to_ascii_lowercase());
            return Ok(TableRef {
                name: rizzdb_core::ParsedObjectName::unqualified(tbl_name),
                alias,
                subquery: None,
                table_func: Some((func_name, args)),
                with_ordinality,
                column_aliases,
                name_span: None,
                lateral,
            });
        }
        if lateral {
            return Err(self.err("LATERAL may only precede a subquery or table function"));
        }
        let alias = self.parse_optional_table_alias()?;
        Ok(TableRef {
            name,
            alias,
            subquery: None,
            table_func: None,
            with_ordinality: false,
            column_aliases: Vec::new(),
            name_span: name_start.zip(name_end),
            lateral: false,
        })
    }
}
