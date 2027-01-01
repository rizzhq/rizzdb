//! Expression precedence, comparison/predicate, operator, postfix, and `CASE` parsing.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use super::*;

impl<'a> Parser<'a> {
    pub(super) fn parse_expr(&mut self) -> Result<SqlExpr> {
        self.with_depth(Self::parse_or)
    }

    /// Consumes one level of [`DepthBudget`], enforces [`Limit::ExprDepth`] and
    /// [`Limit::AstNodes`], runs `f`, and restores the previous budget on exit.
    pub(super) fn with_depth<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let Some(next) = self.depth.try_enter() else {
            Limit::ExprDepth.check(self.depth.max().saturating_add(1), || {
                "expression nesting".into()
            })?;
            unreachable!("Limit::ExprDepth.check rejects max + 1");
        };
        self.bump_nodes(1)?;
        let prev = self.depth;
        self.depth = next;
        let res = f(self);
        self.depth = prev;
        res
    }

    pub(super) fn bump_nodes(&mut self, n: usize) -> Result<()> {
        self.nodes = self.nodes.saturating_add(n);
        Limit::AstNodes.check(self.nodes, || "statement expression".into())
    }

    /// Records the AST height `h` of the expression just constructed and rejects any tree taller
    /// than [`Limit::TreeDepth`], preventing stack overflow during recursive walks and drops.
    pub(super) fn check_height(&mut self, h: usize) -> Result<()> {
        Limit::TreeDepth.check(h, || "expression height".into())?;
        self.last_height = h;
        if h > self.select_max_height {
            self.select_max_height = h;
        }
        Ok(())
    }

    pub(super) fn enter_chain_step(&mut self, operators: usize) -> Result<()> {
        Limit::ArithChain.check(operators, || "an arithmetic expression".into())?;
        self.bump_nodes(1)
    }

    pub(super) fn parse_or(&mut self) -> Result<SqlExpr> {
        let mut parts = vec![self.parse_and()?];
        let mut max_h = self.last_height;
        while self.eat_kw("OR") {
            self.bump_nodes(1)?;
            parts.push(self.parse_and()?);
            max_h = max_h.max(self.last_height);
        }
        self.check_height(max_h + balanced_extra_depth(parts.len()))?;
        Ok(balanced(parts, &|a, b| {
            SqlExpr::Or(Box::new(a), Box::new(b))
        }))
    }

    pub(super) fn parse_and(&mut self) -> Result<SqlExpr> {
        let mut parts = vec![self.parse_not()?];
        let mut max_h = self.last_height;
        while self.eat_kw("AND") {
            self.bump_nodes(1)?;
            parts.push(self.parse_not()?);
            max_h = max_h.max(self.last_height);
        }
        self.check_height(max_h + balanced_extra_depth(parts.len()))?;
        Ok(balanced(parts, &|a, b| {
            SqlExpr::And(Box::new(a), Box::new(b))
        }))
    }

    pub(super) fn parse_not(&mut self) -> Result<SqlExpr> {
        if self.eat_kw("NOT") {
            let inner = self.with_depth(Self::parse_not)?;
            self.check_height(self.last_height + 1)?;
            Ok(SqlExpr::Not(Box::new(inner)))
        } else {
            self.parse_cmp()
        }
    }

    pub(super) fn parse_cmp(&mut self) -> Result<SqlExpr> {
        let lhs = self.parse_concat()?;
        let has_tail = match self.peek() {
            Some(
                Token::Eq
                | Token::Ne
                | Token::Lt
                | Token::Le
                | Token::Gt
                | Token::Ge
                | Token::Tilde
                | Token::NotTilde
                | Token::TildeStar
                | Token::NotTildeStar,
            ) => true,
            Some(Token::Ident(s)) => {
                s.eq_ignore_ascii_case("IS")
                    || s.eq_ignore_ascii_case("ISNULL")
                    || s.eq_ignore_ascii_case("NOTNULL")
                    || s.eq_ignore_ascii_case("NOT")
                    || s.eq_ignore_ascii_case("BETWEEN")
                    || s.eq_ignore_ascii_case("IN")
                    || s.eq_ignore_ascii_case("LIKE")
                    || s.eq_ignore_ascii_case("ILIKE")
                    || s.eq_ignore_ascii_case("OPERATOR")
            }
            _ => false,
        };
        if !has_tail {
            return Ok(lhs);
        }
        self.parse_cmp_tail(lhs)
    }

    #[inline(never)]
    pub(super) fn parse_cmp_tail(&mut self, lhs: SqlExpr) -> Result<SqlExpr> {
        let lhs_h = self.last_height;
        if self.eat_kw("ISNULL") {
            self.bump_nodes(1)?;
            self.check_height(lhs_h + 1)?;
            return Ok(SqlExpr::IsNull(Box::new(lhs)));
        }
        if self.eat_kw("NOTNULL") {
            self.bump_nodes(1)?;
            self.check_height(lhs_h + 1)?;
            return Ok(SqlExpr::IsNotNull(Box::new(lhs)));
        }
        if self.eat_kw("IS") {
            let negated = self.eat_kw("NOT");
            if self.eat_kw("NULL") {
                self.bump_nodes(1)?;
                self.check_height(lhs_h + 1)?;
                return Ok(if negated {
                    SqlExpr::IsNotNull(Box::new(lhs))
                } else {
                    SqlExpr::IsNull(Box::new(lhs))
                });
            }
            if self.eat_kw("TRUE") {
                self.bump_nodes(1)?;
                self.check_height(lhs_h + 1)?;
                return Ok(SqlExpr::Func {
                    name: if negated {
                        "PG_IS_NOT_TRUE"
                    } else {
                        "PG_IS_TRUE"
                    }
                    .to_owned(),
                    args: vec![lhs],
                    arg0_str_span: None,
                });
            }
            if self.eat_kw("FALSE") {
                self.bump_nodes(1)?;
                self.check_height(lhs_h + 1)?;
                return Ok(SqlExpr::Func {
                    name: if negated {
                        "PG_IS_NOT_FALSE"
                    } else {
                        "PG_IS_FALSE"
                    }
                    .to_owned(),
                    args: vec![lhs],
                    arg0_str_span: None,
                });
            }
            if self.eat_kw("UNKNOWN") {
                self.bump_nodes(1)?;
                self.check_height(lhs_h + 1)?;
                return Ok(SqlExpr::Func {
                    name: if negated {
                        "PG_IS_NOT_UNKNOWN"
                    } else {
                        "PG_IS_UNKNOWN"
                    }
                    .to_owned(),
                    args: vec![lhs],
                    arg0_str_span: None,
                });
            }
            if self.eat_kw("DISTINCT") {
                self.expect_kw("FROM")?;
                let rhs = self.parse_concat()?;
                self.check_height(lhs_h.max(self.last_height) + 1)?;
                return Ok(SqlExpr::Func {
                    name: if negated {
                        "IS_NOT_DISTINCT_FROM"
                    } else {
                        "IS_DISTINCT_FROM"
                    }
                    .to_owned(),
                    args: vec![lhs, rhs],
                    arg0_str_span: None,
                });
            }
            return Err(self.err(format!(
                "expected NULL, TRUE, FALSE, UNKNOWN, or DISTINCT FROM after IS, found {:?}",
                self.peek()
            )));
        }
        // `[NOT] BETWEEN low AND high`, `[NOT] IN (e1, ...)`, `[NOT] LIKE|ILIKE pattern`
        if self.is_kw("NOT")
            && matches!(
                self.peek_next(),
                Some(Token::Ident(s))
                    if s.eq_ignore_ascii_case("BETWEEN")
                        || s.eq_ignore_ascii_case("IN")
                        || s.eq_ignore_ascii_case("LIKE")
                        || s.eq_ignore_ascii_case("ILIKE")
            )
        {
            self.pos += 1;
            if self.eat_kw("BETWEEN") {
                return self.parse_between(lhs, lhs_h, true);
            }
            if self.eat_kw("IN") {
                return self.parse_in_list(lhs, lhs_h, true);
            }
            if self.eat_kw("LIKE") {
                let pattern = self.parse_concat()?;
                let pat_h = self.last_height;
                return self.finish_like(lhs, lhs_h, pattern, pat_h, false, true);
            }
            if self.eat_kw("ILIKE") {
                let pattern = self.parse_concat()?;
                let pat_h = self.last_height;
                return self.finish_like(lhs, lhs_h, pattern, pat_h, true, true);
            }
            unreachable!("guarded by peek_next");
        }
        if self.eat_kw("BETWEEN") {
            return self.parse_between(lhs, lhs_h, false);
        }
        if self.eat_kw("IN") {
            return self.parse_in_list(lhs, lhs_h, false);
        }
        if self.eat_kw("LIKE") {
            let pattern = self.parse_concat()?;
            let pat_h = self.last_height;
            return self.finish_like(lhs, lhs_h, pattern, pat_h, false, false);
        }
        if self.eat_kw("ILIKE") {
            let pattern = self.parse_concat()?;
            let pat_h = self.last_height;
            return self.finish_like(lhs, lhs_h, pattern, pat_h, true, false);
        }
        // PostgreSQL schema-qualified operator syntax: `expr OPERATOR(pg_catalog.~) pattern`.
        if self.eat_kw("OPERATOR") {
            self.expect(&Token::LParen)?;
            if self.is_kw("PG_CATALOG") && self.peek_next() == Some(&Token::Dot) {
                self.pos += 2;
            }
            let op_tok = self.bump();
            self.expect(&Token::RParen)?;
            let rhs = self.parse_concat()?;
            let extra = if matches!(op_tok, Some(Token::NotTilde | Token::NotTildeStar)) {
                2
            } else {
                1
            };
            self.check_height(lhs_h.max(self.last_height) + extra)?;
            return self.build_pg_operator(lhs, op_tok, rhs);
        }
        if matches!(
            self.peek(),
            Some(Token::Tilde | Token::NotTilde | Token::TildeStar | Token::NotTildeStar)
        ) {
            let op_tok = self.bump();
            let rhs = self.parse_concat()?;
            let extra = if matches!(op_tok, Some(Token::NotTilde | Token::NotTildeStar)) {
                2
            } else {
                1
            };
            self.check_height(lhs_h.max(self.last_height) + extra)?;
            return self.build_pg_operator(lhs, op_tok, rhs);
        }
        let op = match self.peek() {
            Some(Token::Eq) => Some(CmpOp::Eq),
            Some(Token::Ne) => Some(CmpOp::Ne),
            Some(Token::Lt) => Some(CmpOp::Lt),
            Some(Token::Le) => Some(CmpOp::Le),
            Some(Token::Gt) => Some(CmpOp::Gt),
            Some(Token::Ge) => Some(CmpOp::Ge),
            _ => None,
        };
        if let Some(op) = op {
            self.pos += 1;
            if (self.is_kw("ANY") || self.is_kw("SOME") || self.is_kw("ALL"))
                && self.peek_next() == Some(&Token::LParen)
            {
                let is_all = self.eat_kw("ALL");
                if !is_all {
                    let _ = self.bump(); // ANY or SOME
                }
                return self.parse_quantified_cmp(lhs, lhs_h, op, is_all);
            }
            let rhs = self.parse_concat()?;
            self.check_height(lhs_h.max(self.last_height) + 1)?;
            Ok(SqlExpr::Cmp(op, Box::new(lhs), Box::new(rhs)))
        } else {
            self.last_height = lhs_h;
            Ok(lhs)
        }
    }

    pub(super) fn finish_like(
        &mut self,
        lhs: SqlExpr,
        lhs_h: usize,
        pattern: SqlExpr,
        pat_h: usize,
        case_insensitive: bool,
        negated: bool,
    ) -> Result<SqlExpr> {
        let mut max_h = lhs_h.max(pat_h);
        if self.eat_kw("ESCAPE") {
            let esc = self.parse_concat()?;
            max_h = max_h.max(self.last_height);
            self.check_height(max_h + 1 + usize::from(negated))?;
            let func = SqlExpr::Func {
                name: if case_insensitive {
                    "PG_ILIKE_ESCAPE"
                } else {
                    "PG_LIKE_ESCAPE"
                }
                .to_owned(),
                args: vec![lhs, pattern, esc],
                arg0_str_span: None,
            };
            return Ok(if negated {
                SqlExpr::Not(Box::new(func))
            } else {
                func
            });
        }
        let plain_literal = matches!(
            &pattern,
            SqlExpr::Literal(Value::Text(s)) if !s.contains('\\')
        );
        if !plain_literal {
            self.check_height(max_h + 1 + usize::from(negated))?;
            let func = SqlExpr::Func {
                name: if case_insensitive {
                    "PG_ILIKE_ESCAPE"
                } else {
                    "PG_LIKE_ESCAPE"
                }
                .to_owned(),
                args: vec![lhs, pattern, SqlExpr::Literal(Value::text("\\"))],
                arg0_str_span: None,
            };
            return Ok(if negated {
                SqlExpr::Not(Box::new(func))
            } else {
                func
            });
        }
        if case_insensitive {
            self.check_height(max_h + 2)?;
            Ok(SqlExpr::Like {
                expr: Box::new(SqlExpr::Func {
                    name: "LOWER".to_owned(),
                    args: vec![lhs],
                    arg0_str_span: None,
                }),
                pattern: Box::new(SqlExpr::Func {
                    name: "LOWER".to_owned(),
                    args: vec![pattern],
                    arg0_str_span: None,
                }),
                negated,
            })
        } else {
            self.check_height(max_h + 1)?;
            Ok(SqlExpr::Like {
                expr: Box::new(lhs),
                pattern: Box::new(pattern),
                negated,
            })
        }
    }

    pub(super) fn build_pg_operator(
        &self,
        lhs: SqlExpr,
        op_tok: Option<Token>,
        rhs: SqlExpr,
    ) -> Result<SqlExpr> {
        match op_tok {
            Some(Token::Tilde) => Ok(SqlExpr::Func {
                name: "PG_REGEX_MATCH".to_owned(),
                args: vec![lhs, rhs],
                arg0_str_span: None,
            }),
            Some(Token::NotTilde) => Ok(SqlExpr::Not(Box::new(SqlExpr::Func {
                name: "PG_REGEX_MATCH".to_owned(),
                args: vec![lhs, rhs],
                arg0_str_span: None,
            }))),
            Some(Token::TildeStar) => Ok(SqlExpr::Func {
                name: "PG_REGEX_IMATCH".to_owned(),
                args: vec![lhs, rhs],
                arg0_str_span: None,
            }),
            Some(Token::NotTildeStar) => Ok(SqlExpr::Not(Box::new(SqlExpr::Func {
                name: "PG_REGEX_IMATCH".to_owned(),
                args: vec![lhs, rhs],
                arg0_str_span: None,
            }))),
            Some(Token::Eq) => Ok(SqlExpr::Cmp(CmpOp::Eq, Box::new(lhs), Box::new(rhs))),
            Some(Token::Ne) => Ok(SqlExpr::Cmp(CmpOp::Ne, Box::new(lhs), Box::new(rhs))),
            Some(Token::Lt) => Ok(SqlExpr::Cmp(CmpOp::Lt, Box::new(lhs), Box::new(rhs))),
            Some(Token::Le) => Ok(SqlExpr::Cmp(CmpOp::Le, Box::new(lhs), Box::new(rhs))),
            Some(Token::Gt) => Ok(SqlExpr::Cmp(CmpOp::Gt, Box::new(lhs), Box::new(rhs))),
            Some(Token::Ge) => Ok(SqlExpr::Cmp(CmpOp::Ge, Box::new(lhs), Box::new(rhs))),
            other => Err(self.err(format!("unsupported OPERATOR({other:?})"))),
        }
    }

    /// Whether the tokens at `self.pos` (immediately inside `IN (`, `ANY (`, or `ALL (`) start a
    /// subquery or parenthesized subquery/set-operation rather than a value list, tuple list
    /// (`((1, 2))`), or expression starting with a scalar subquery (`(SELECT 1) + 1`,
    /// `(SELECT 1), 2`, `((SELECT 1), 2)`).
    pub(super) fn starts_subquery(&self) -> bool {
        if self.is_kw("SELECT") || self.is_kw("WITH") || self.is_kw("VALUES") {
            return true;
        }
        if self.peek() != Some(&Token::LParen) {
            return false;
        }
        let mut i = self.pos;
        let mut open_parens = 0usize;
        while self.tokens.get(i) == Some(&Token::LParen) {
            open_parens = open_parens.saturating_add(1);
            i = i.saturating_add(1);
        }
        let is_query_kw = matches!(
            self.tokens.get(i),
            Some(Token::Ident(s))
                if s.eq_ignore_ascii_case("SELECT")
                    || s.eq_ignore_ascii_case("WITH")
                    || s.eq_ignore_ascii_case("VALUES")
        );
        if !is_query_kw {
            return false;
        }
        // Every closing `)` that matches one of the leading `open_parens` must be followed by
        // either `)` (closing an enclosing paren/IN/ANY/ALL) or a query tail keyword (set-op,
        // ORDER, LIMIT, OFFSET, FETCH, FOR) — never `,` or an infix operator like `+`.
        let mut depth = open_parens;
        let mut min_depth_seen = open_parens;
        while let Some(tok) = self.tokens.get(i) {
            match tok {
                Token::LParen => depth = depth.saturating_add(1),
                Token::RParen => {
                    depth = depth.saturating_sub(1);
                    if depth < min_depth_seen {
                        min_depth_seen = depth;
                        let next = i.checked_add(1).and_then(|idx| self.tokens.get(idx));
                        let valid_after = match next {
                            Some(Token::RParen) => true,
                            Some(Token::Ident(s)) => {
                                s.eq_ignore_ascii_case("UNION")
                                    || s.eq_ignore_ascii_case("INTERSECT")
                                    || s.eq_ignore_ascii_case("EXCEPT")
                                    || s.eq_ignore_ascii_case("ORDER")
                                    || s.eq_ignore_ascii_case("LIMIT")
                                    || s.eq_ignore_ascii_case("OFFSET")
                                    || s.eq_ignore_ascii_case("FETCH")
                                    || s.eq_ignore_ascii_case("FOR")
                            }
                            _ => false,
                        };
                        if !valid_after {
                            return false;
                        }
                        if depth == 0 {
                            return true;
                        }
                    }
                }
                _ => {}
            }
            i = i.saturating_add(1);
        }
        false
    }

    pub(super) fn parse_quantified_cmp(
        &mut self,
        lhs: SqlExpr,
        lhs_h: usize,
        op: CmpOp,
        is_all: bool,
    ) -> Result<SqlExpr> {
        self.expect(&Token::LParen)?;
        if self.starts_subquery() {
            let sub = self.parse_select()?;
            self.expect(&Token::RParen)?;
            self.check_height(lhs_h.max(self.last_height).saturating_add(1))?;
            if op == CmpOp::Eq && !is_all {
                return Ok(SqlExpr::InSubquery {
                    expr: Box::new(lhs),
                    subquery: Box::new(sub),
                    negated: false,
                });
            }
            if op == CmpOp::Ne && is_all {
                return Ok(SqlExpr::InSubquery {
                    expr: Box::new(lhs),
                    subquery: Box::new(sub),
                    negated: true,
                });
            }
            return Err(self.err("only = ANY(subquery) and <> ALL(subquery) are supported"));
        }
        if self.is_kw("ARRAY") && self.peek_next() == Some(&Token::LBracket) {
            self.pos += 1;
            self.expect(&Token::LBracket)?;
            let mut elems = Vec::new();
            let mut max_h = lhs_h;
            if self.peek() != Some(&Token::RBracket) {
                loop {
                    let elem = self.parse_expr()?;
                    max_h = max_h.max(self.last_height);
                    self.bump_nodes(1)?;
                    elems.push(elem);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
            }
            self.expect(&Token::RBracket)?;
            // Apply optional `::type[]` cast(s) on the ARRAY literal to every element so
            // element coercion and validation match PostgreSQL (`1 = ANY(ARRAY[1.4, 2.6]::int[])`).
            let mut cast_chain = 0usize;
            let mut last_elem_dt: Option<SqlTypeName> = None;
            while self.consume_if(&Token::DoubleColon) {
                cast_chain += 1;
                self.enter_chain_step(cast_chain)?;
                let is_bare_numeric = ((self.is_kw("NUMERIC") || self.is_kw("DECIMAL"))
                    && self.peek_next() != Some(&Token::LParen))
                    || (self.is_kw("PG_CATALOG")
                        && self.tokens.get(self.pos + 1) == Some(&Token::Dot)
                        && matches!(
                            self.tokens.get(self.pos + 2),
                            Some(Token::Ident(s))
                                if s.eq_ignore_ascii_case("NUMERIC")
                                    || s.eq_ignore_ascii_case("DECIMAL")
                        )
                        && self.tokens.get(self.pos + 3) != Some(&Token::LParen));
                let (elem_ty, elem_bound) = self.parse_sql_type_base_with_bound()?;
                if self.consume_if(&Token::LBracket) {
                    self.expect(&Token::RBracket)?;
                } else {
                    return Err(
                        self.err("ANY/ALL array cast requires an array target type (`type[]`)")
                    );
                }
                last_elem_dt = Some(elem_ty.clone());
                max_h += 1;
                self.check_height(max_h)?;
                self.bump_nodes(elems.len())?;
                let elem_target = match elem_ty {
                    SqlTypeName::Builtin(elem_dt) => {
                        let base = if is_bare_numeric {
                            rizzdb_core::CastTarget::UnboundedNumeric
                        } else {
                            rizzdb_core::CastTarget::scalar_bounded(elem_dt, elem_bound)
                        };
                        SqlCastTarget::Builtin(base)
                    }
                    SqlTypeName::UserDefined { name, .. } => SqlCastTarget::UserDefined {
                        name: Box::new(name),
                        array_dims: 0,
                    },
                };
                elems = elems
                    .into_iter()
                    .map(|e| apply_cast_target(e, elem_target.clone()))
                    .collect();
            }
            self.expect(&Token::RParen)?;
            if elems.is_empty() {
                self.bump_nodes(2)?;
                self.check_height(lhs_h + 1)?;
                let arr_arg = match last_elem_dt {
                    Some(SqlTypeName::Builtin(dt)) => match DataType::array_of(dt) {
                        Some(arr_dt) => SqlExpr::Cast {
                            expr: Box::new(SqlExpr::Literal(Value::text("{}"))),
                            target: SqlCastTarget::Builtin(rizzdb_core::CastTarget::scalar(arr_dt)),
                        },
                        None => SqlExpr::Literal(Value::text("{}")),
                    },
                    Some(SqlTypeName::UserDefined { name, .. }) => SqlExpr::Cast {
                        expr: Box::new(SqlExpr::Literal(Value::text("{}"))),
                        target: SqlCastTarget::UserDefined {
                            name: Box::new(name),
                            array_dims: 1,
                        },
                    },
                    None => SqlExpr::Literal(Value::text("{}")),
                };
                return Ok(SqlExpr::Func {
                    name: if is_all {
                        "PG_CMP_ALL_ARRAY"
                    } else {
                        "PG_CMP_ANY_ARRAY"
                    }
                    .to_owned(),
                    args: vec![SqlExpr::Literal(Value::text(cmp_op_tag(op))), lhs, arr_arg],
                    arg0_str_span: None,
                });
            }
            if is_leaf_expr(&lhs) {
                self.bump_nodes(elems.len())?;
                self.check_height(max_h + 1 + balanced_extra_depth(elems.len()))?;
                let items: Vec<SqlExpr> = elems
                    .into_iter()
                    .map(|elem| SqlExpr::Cmp(op, Box::new(lhs.clone()), Box::new(elem)))
                    .collect();
                return Ok(if is_all {
                    balanced(items, &|a, b| SqlExpr::And(Box::new(a), Box::new(b)))
                } else {
                    balanced(items, &|a, b| SqlExpr::Or(Box::new(a), Box::new(b)))
                });
            }
            self.check_height(max_h + 1)?;
            let mut args = Vec::with_capacity(elems.len() + 2);
            args.push(SqlExpr::Literal(Value::text(cmp_op_tag(op))));
            args.push(lhs);
            args.extend(elems);
            return Ok(SqlExpr::Func {
                name: if is_all {
                    "PG_CMP_ALL_LIST"
                } else {
                    "PG_CMP_ANY_LIST"
                }
                .to_owned(),
                args,
                arg0_str_span: None,
            });
        }
        let rhs = self.parse_expr()?;
        self.expect(&Token::RParen)?;
        self.check_height(lhs_h.max(self.last_height) + 1)?;
        Ok(SqlExpr::Func {
            name: if is_all {
                "PG_CMP_ALL_ARRAY"
            } else {
                "PG_CMP_ANY_ARRAY"
            }
            .to_owned(),
            args: vec![SqlExpr::Literal(Value::text(cmp_op_tag(op))), lhs, rhs],
            arg0_str_span: None,
        })
    }

    pub(super) fn parse_between(
        &mut self,
        lhs: SqlExpr,
        lhs_h: usize,
        negated: bool,
    ) -> Result<SqlExpr> {
        let symmetric = if self.eat_kw("SYMMETRIC") {
            true
        } else {
            self.eat_kw("ASYMMETRIC");
            false
        };
        let low = self.parse_concat()?;
        let low_h = self.last_height;
        self.expect_kw("AND")?;
        let high = self.parse_concat()?;
        let max_h = lhs_h.max(low_h).max(self.last_height);
        let pred = if symmetric {
            if is_leaf_expr(&lhs) && is_leaf_expr(&low) && is_leaf_expr(&high) {
                self.bump_nodes(7)?;
                self.check_height(max_h + 3 + usize::from(negated))?;
                let fwd = SqlExpr::And(
                    Box::new(SqlExpr::Cmp(
                        CmpOp::Ge,
                        Box::new(lhs.clone()),
                        Box::new(low.clone()),
                    )),
                    Box::new(SqlExpr::Cmp(
                        CmpOp::Le,
                        Box::new(lhs.clone()),
                        Box::new(high.clone()),
                    )),
                );
                let rev = SqlExpr::And(
                    Box::new(SqlExpr::Cmp(
                        CmpOp::Ge,
                        Box::new(lhs.clone()),
                        Box::new(high),
                    )),
                    Box::new(SqlExpr::Cmp(CmpOp::Le, Box::new(lhs), Box::new(low))),
                );
                SqlExpr::Or(Box::new(fwd), Box::new(rev))
            } else {
                self.bump_nodes(1)?;
                self.check_height(max_h + 1 + usize::from(negated))?;
                SqlExpr::Func {
                    name: "PG_BETWEEN_SYMMETRIC".to_owned(),
                    args: vec![lhs, low, high],
                    arg0_str_span: None,
                }
            }
        } else if is_leaf_expr(&lhs) {
            self.bump_nodes(3)?;
            self.check_height(max_h + 2 + usize::from(negated))?;
            SqlExpr::And(
                Box::new(SqlExpr::Cmp(
                    CmpOp::Ge,
                    Box::new(lhs.clone()),
                    Box::new(low),
                )),
                Box::new(SqlExpr::Cmp(CmpOp::Le, Box::new(lhs), Box::new(high))),
            )
        } else {
            self.bump_nodes(1)?;
            self.check_height(max_h + 1 + usize::from(negated))?;
            SqlExpr::Func {
                name: "PG_BETWEEN".to_owned(),
                args: vec![lhs, low, high],
                arg0_str_span: None,
            }
        };
        Ok(if negated {
            SqlExpr::Not(Box::new(pred))
        } else {
            pred
        })
    }

    pub(super) fn parse_in_list(
        &mut self,
        lhs: SqlExpr,
        lhs_h: usize,
        negated: bool,
    ) -> Result<SqlExpr> {
        self.expect(&Token::LParen)?;
        if self.starts_subquery() {
            let sub = self.parse_select()?;
            self.expect(&Token::RParen)?;
            self.check_height(lhs_h.max(self.last_height).saturating_add(1))?;
            return Ok(SqlExpr::InSubquery {
                expr: Box::new(lhs),
                subquery: Box::new(sub),
                negated,
            });
        }
        if self.peek() == Some(&Token::RParen) {
            return Err(self.err("empty IN (...) list is not supported"));
        }
        let mut elems = Vec::new();
        let mut max_h = lhs_h;
        loop {
            let item = self.parse_expr()?;
            max_h = max_h.max(self.last_height);
            self.bump_nodes(1)?;
            elems.push(item);
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        let expr = if is_leaf_expr(&lhs) {
            self.bump_nodes(elems.len())?;
            self.check_height(
                max_h + 1 + balanced_extra_depth(elems.len()) + usize::from(negated),
            )?;
            let items: Vec<SqlExpr> = elems
                .into_iter()
                .map(|item| SqlExpr::Cmp(CmpOp::Eq, Box::new(lhs.clone()), Box::new(item)))
                .collect();
            balanced(items, &|a, b| SqlExpr::Or(Box::new(a), Box::new(b)))
        } else {
            self.check_height(max_h + 1 + usize::from(negated))?;
            let mut args = Vec::with_capacity(elems.len() + 1);
            args.push(lhs);
            args.extend(elems);
            SqlExpr::Func {
                name: "PG_IN_LIST".to_owned(),
                args,
                arg0_str_span: None,
            }
        };
        Ok(if negated {
            SqlExpr::Not(Box::new(expr))
        } else {
            expr
        })
    }

    pub(super) fn parse_concat_operand(&mut self) -> Result<SqlExpr> {
        if self.consume_if(&Token::Tilde) {
            let inner = self.with_depth(Self::parse_concat_operand)?;
            self.check_height(self.last_height + 1)?;
            return Ok(SqlExpr::Func {
                name: "BIT_NOT".to_owned(),
                args: vec![inner],
                arg0_str_span: None,
            });
        }
        self.parse_additive()
    }

    pub(super) fn parse_concat(&mut self) -> Result<SqlExpr> {
        let mut lhs = self.parse_concat_operand()?;
        let mut lhs_h = self.last_height;
        let mut chain = 0usize;
        loop {
            let fn_name = match self.peek() {
                Some(Token::Concat) => "CONCAT_OP",
                Some(Token::Amp) => "BIT_AND",
                Some(Token::Pipe) => "BIT_OR",
                Some(Token::Hash) => "BIT_XOR",
                Some(Token::Shl) => "BIT_SHL",
                Some(Token::Shr) => "BIT_SHR",
                Some(Token::HashArrow) => "JSONB_PATH_EXTRACT",
                Some(Token::HashArrowText) => "JSONB_PATH_EXTRACT_TEXT",
                Some(Token::HashMinus) => "JSONB_DELETE_PATH",
                Some(Token::AtGt) => "OP_CONTAINS",
                Some(Token::LtAt) => "OP_CONTAINED",
                Some(Token::Question) => "JSONB_EXISTS",
                Some(Token::QuestionPipe) => "JSONB_EXISTS_ANY",
                Some(Token::QuestionAmp) => "JSONB_EXISTS_ALL",
                _ => break,
            };
            self.pos += 1;
            chain += 1;
            self.enter_chain_step(chain)?;
            let rhs = self.parse_concat_operand()?;
            lhs_h = lhs_h.max(self.last_height) + 1;
            self.check_height(lhs_h)?;
            lhs = SqlExpr::Func {
                name: fn_name.to_owned(),
                args: vec![lhs, rhs],
                arg0_str_span: None,
            };
        }
        self.last_height = lhs_h;
        Ok(lhs)
    }

    pub(super) fn parse_additive(&mut self) -> Result<SqlExpr> {
        let mut lhs = self.parse_multiplicative()?;
        let mut lhs_h = self.last_height;
        let mut chain = 0usize;
        loop {
            let op = match self.peek() {
                Some(Token::Plus) => Some(SqlArithOp::Add),
                Some(Token::Minus) => Some(SqlArithOp::Sub),
                _ => None,
            };
            let Some(op) = op else {
                break;
            };
            self.pos += 1;
            chain += 1;
            self.enter_chain_step(chain)?;
            let rhs = self.parse_multiplicative()?;
            lhs_h = lhs_h.max(self.last_height) + 1;
            self.check_height(lhs_h)?;
            lhs = SqlExpr::BinOp(op, Box::new(lhs), Box::new(rhs));
        }
        self.last_height = lhs_h;
        Ok(lhs)
    }

    pub(super) fn parse_multiplicative(&mut self) -> Result<SqlExpr> {
        let mut lhs = self.parse_at_time_zone()?;
        let mut lhs_h = self.last_height;
        let mut chain = 0usize;
        loop {
            let op = match self.peek() {
                Some(Token::Star) => Some(SqlArithOp::Mul),
                Some(Token::Slash) => Some(SqlArithOp::Div),
                Some(Token::Percent) => Some(SqlArithOp::Mod),
                _ => None,
            };
            let Some(op) = op else {
                break;
            };
            self.pos += 1;
            chain += 1;
            self.enter_chain_step(chain)?;
            let rhs = self.parse_at_time_zone()?;
            lhs_h = lhs_h.max(self.last_height) + 1;
            self.check_height(lhs_h)?;
            lhs = SqlExpr::BinOp(op, Box::new(lhs), Box::new(rhs));
        }
        self.last_height = lhs_h;
        Ok(lhs)
    }

    /// Parses left-associative `<expr> AT TIME ZONE <tz>` (`docs/internals/sql-and-types.md`), positioned directly
    /// between multiplicative operators and unary/postfix operators to match PostgreSQL `gram.y`.
    pub(super) fn parse_at_time_zone(&mut self) -> Result<SqlExpr> {
        let mut lhs = self.parse_unary()?;
        let mut lhs_h = self.last_height;
        let mut chain = 0usize;
        while self.is_kw("AT")
            && matches!(
                self.tokens.get(self.pos + 1),
                Some(Token::Ident(t)) if t.eq_ignore_ascii_case("TIME")
            )
            && matches!(
                self.tokens.get(self.pos + 2),
                Some(Token::Ident(z)) if z.eq_ignore_ascii_case("ZONE")
            )
        {
            self.pos += 3;
            chain += 1;
            self.enter_chain_step(chain)?;
            let rhs = self.parse_unary()?;
            lhs_h = lhs_h.max(self.last_height) + 1;
            self.check_height(lhs_h)?;
            lhs = SqlExpr::Func {
                name: "PG_AT_TIME_ZONE".to_owned(),
                args: vec![lhs, rhs],
                arg0_str_span: None,
            };
        }
        self.last_height = lhs_h;
        Ok(lhs)
    }

    pub(super) fn parse_unary(&mut self) -> Result<SqlExpr> {
        if self.peek() == Some(&Token::Minus)
            && !matches!(
                self.peek_next(),
                Some(Token::Int(_) | Token::Float(_) | Token::Decimal(_))
            )
        {
            self.pos += 1;
            let inner = self.with_depth(Self::parse_unary)?;
            self.check_height(self.last_height + 1)?;
            return Ok(SqlExpr::Neg(Box::new(inner)));
        }
        self.parse_postfix()
    }

    pub(super) fn is_bare_numeric_at(&self, pos: usize) -> Option<usize> {
        let is_num_tok = |t: Option<&Token>| {
            matches!(
                t,
                Some(Token::Ident(s))
                    if s.eq_ignore_ascii_case("NUMERIC") || s.eq_ignore_ascii_case("DECIMAL")
            )
        };
        if is_num_tok(self.tokens.get(pos))
            && !matches!(
                self.tokens.get(pos + 1),
                Some(Token::LParen | Token::LBracket)
            )
        {
            return Some(pos + 1);
        }
        if matches!(
            self.tokens.get(pos),
            Some(Token::Ident(s)) if s.eq_ignore_ascii_case("PG_CATALOG")
        ) && self.tokens.get(pos + 1) == Some(&Token::Dot)
            && is_num_tok(self.tokens.get(pos + 2))
            && !matches!(
                self.tokens.get(pos + 3),
                Some(Token::LParen | Token::LBracket)
            )
        {
            return Some(pos + 3);
        }
        None
    }

    #[inline(never)]
    pub(super) fn try_parse_decimal_postfix_cast(&mut self) -> Result<Option<SqlExpr>> {
        let start_pos = self.pos;
        let lit = if self.consume_if(&Token::LParen) {
            match self.try_take_decimal_or_float() {
                Some(v) if self.consume_if(&Token::RParen) => Some(v),
                _ => {
                    self.pos = start_pos;
                    None
                }
            }
        } else {
            self.try_take_decimal_or_float()
        };
        let Some(lit) = lit else {
            return Ok(None);
        };
        if self.peek() != Some(&Token::DoubleColon) {
            self.pos = start_pos;
            return Ok(None);
        }
        let save = self.pos;
        self.pos += 1;
        match lit {
            super::primary::ParsedNumLit::Decimal(dec) => {
                if let Some(after_num) = self.is_bare_numeric_at(self.pos) {
                    self.pos = after_num;
                    self.last_height = 1;
                    return Ok(Some(SqlExpr::Literal(Value::parse_decimal_untyped(&dec)?)));
                }
                let data_type = self.parse_data_type()?;
                if self.peek() == Some(&Token::LBracket) {
                    self.pos = save;
                    self.last_height = 1;
                    return Ok(Some(SqlExpr::Literal(Value::parse_decimal_untyped(&dec)?)));
                }
                if let Some(val) = data_type.parse_decimal_literal(&dec)? {
                    self.last_height = 1;
                    Ok(Some(SqlExpr::Literal(val)))
                } else if data_type == DataType::Float64 {
                    self.last_height = 1;
                    Ok(Some(SqlExpr::Literal(Value::float(
                        self.parse_finite_f64(&dec)?,
                    ))))
                } else if data_type == DataType::Float32 {
                    self.last_height = 1;
                    Ok(Some(SqlExpr::Literal(Value::float32(
                        self.parse_finite_f32(&dec)?,
                    ))))
                } else {
                    self.pos = save;
                    self.last_height = 1;
                    Ok(Some(SqlExpr::Literal(Value::parse_decimal_untyped(&dec)?)))
                }
            }
            super::primary::ParsedNumLit::Float(f) => {
                if let Ok(data_type) = self.parse_data_type()
                    && self.peek() != Some(&Token::LBracket)
                {
                    if data_type == DataType::Float64 {
                        self.last_height = 1;
                        return Ok(Some(SqlExpr::Literal(Value::float(f))));
                    }
                    if data_type == DataType::Float32 {
                        self.last_height = 1;
                        return Ok(Some(SqlExpr::Literal(Value::float32(
                            Self::cast_f64_to_f32(f)?,
                        ))));
                    }
                }
                self.pos = save;
                self.last_height = 1;
                Ok(Some(SqlExpr::Literal(Value::float(f))))
            }
        }
    }

    pub(super) fn parse_postfix(&mut self) -> Result<SqlExpr> {
        let lhs = if matches!(
            self.peek(),
            Some(Token::LParen | Token::Decimal(_) | Token::Float(_) | Token::Minus)
        ) {
            match self.try_parse_decimal_postfix_cast()? {
                Some(expr) => expr,
                None => self.parse_primary()?,
            }
        } else {
            self.parse_primary()?
        };
        if !matches!(
            self.peek(),
            Some(Token::Arrow | Token::ArrowText | Token::DoubleColon | Token::LBracket)
        ) && !self.is_kw("COLLATE")
        {
            return Ok(lhs);
        }
        self.parse_postfix_tail(lhs)
    }

    #[inline(never)]
    pub(super) fn parse_json_key(&mut self) -> Result<SqlExpr> {
        if self.consume_if(&Token::Minus) {
            let expr = self.parse_primary()?;
            self.check_height(self.last_height + 1)?;
            return Ok(SqlExpr::Neg(Box::new(expr)));
        }
        let _ = self.consume_if(&Token::Plus);
        self.parse_primary()
    }

    #[inline(never)]
    pub(super) fn parse_position(&mut self) -> Result<SqlExpr> {
        self.with_depth(|p| {
            p.pos += 2; // consume POSITION and '('
            let sub = p.parse_concat()?;
            let sub_h = p.last_height;
            p.expect_kw("IN")?;
            let haystack = p.parse_expr()?;
            let h = sub_h.max(p.last_height) + 1;
            p.expect(&Token::RParen)?;
            p.check_height(h)?;
            Ok(SqlExpr::Func {
                name: "POSITION".to_owned(),
                args: vec![sub, haystack],
                arg0_str_span: None,
            })
        })
    }

    #[inline(never)]
    pub(super) fn parse_postfix_tail(&mut self, mut lhs: SqlExpr) -> Result<SqlExpr> {
        let mut lhs_h = self.last_height;
        let mut chain = 0usize;
        loop {
            if self.consume_if(&Token::Arrow) {
                chain += 1;
                self.enter_chain_step(chain)?;
                let key = self.parse_json_key()?;
                lhs_h = lhs_h.max(self.last_height) + 1;
                self.check_height(lhs_h)?;
                lhs = fuse_json_step(lhs, key, false);
            } else if self.consume_if(&Token::ArrowText) {
                chain += 1;
                self.enter_chain_step(chain)?;
                let key = self.parse_json_key()?;
                lhs_h = lhs_h.max(self.last_height) + 1;
                self.check_height(lhs_h)?;
                lhs = fuse_json_step(lhs, key, true);
            } else if self.consume_if(&Token::DoubleColon) {
                chain += 1;
                self.enter_chain_step(chain)?;
                lhs_h += 1;
                self.check_height(lhs_h)?;
                let is_regclass = (self.is_kw("REGCLASS")
                    && self.peek_next() != Some(&Token::LBracket))
                    || (self.is_kw("PG_CATALOG")
                        && self.tokens.get(self.pos + 1) == Some(&Token::Dot)
                        && matches!(
                            self.tokens.get(self.pos + 2),
                            Some(Token::Ident(s)) if s.eq_ignore_ascii_case("REGCLASS")
                        )
                        && self.tokens.get(self.pos + 3) != Some(&Token::LBracket));
                let is_regtype = (self.is_kw("REGTYPE")
                    && self.peek_next() != Some(&Token::LBracket))
                    || (self.is_kw("PG_CATALOG")
                        && self.tokens.get(self.pos + 1) == Some(&Token::Dot)
                        && matches!(
                            self.tokens.get(self.pos + 2),
                            Some(Token::Ident(s)) if s.eq_ignore_ascii_case("REGTYPE")
                        )
                        && self.tokens.get(self.pos + 3) != Some(&Token::LBracket));
                let is_bare_numeric = ((self.is_kw("NUMERIC") || self.is_kw("DECIMAL"))
                    && self.peek_next() != Some(&Token::LParen))
                    || (self.is_kw("PG_CATALOG")
                        && self.tokens.get(self.pos + 1) == Some(&Token::Dot)
                        && matches!(
                            self.tokens.get(self.pos + 2),
                            Some(Token::Ident(s))
                                if s.eq_ignore_ascii_case("NUMERIC")
                                    || s.eq_ignore_ascii_case("DECIMAL")
                        )
                        && self.tokens.get(self.pos + 3) != Some(&Token::LParen));
                if is_regclass || is_regtype {
                    let _ = self.parse_data_type()?;
                    lhs = SqlExpr::Func {
                        name: if is_regclass {
                            "PG_REGCLASS".to_owned()
                        } else {
                            "PG_REGTYPE".to_owned()
                        },
                        args: vec![lhs],
                        arg0_str_span: None,
                    };
                } else {
                    let (sql_ty, bound) = self.parse_sql_type_base_with_bound()?;
                    let mut array_dims = 0usize;
                    while self.consume_if(&Token::LBracket) {
                        self.expect(&Token::RBracket)?;
                        array_dims += 1;
                        if array_dims > 6 {
                            return Err(Error::InvalidQuery {
                                kind: rizzdb_core::QueryErrorKind::Syntax,
                                message: "array dimensions exceed maximum (6)".to_owned(),
                            });
                        }
                        self.bump_nodes(1)?;
                    }
                    let target = match sql_ty {
                        SqlTypeName::Builtin(data_type) => {
                            let base = if is_bare_numeric {
                                rizzdb_core::CastTarget::UnboundedNumeric
                            } else {
                                rizzdb_core::CastTarget::scalar_bounded(data_type, bound)
                            };
                            SqlCastTarget::Builtin(base.with_array_dims(array_dims))
                        }
                        SqlTypeName::UserDefined { name, .. } => SqlCastTarget::UserDefined {
                            name: Box::new(name),
                            array_dims,
                        },
                    };
                    if array_dims > 0
                        && let SqlExpr::Func { name, .. } = &lhs
                        && name == "PG_ARRAY"
                    {
                        self.bump_nodes(count_array_cast_leaves(&lhs, array_dims))?;
                    }
                    lhs = apply_cast_target(lhs, target);
                }
            } else if self.consume_if(&Token::LBracket) {
                chain += 1;
                self.enter_chain_step(chain)?;
                let idx = self.parse_expr()?;
                lhs_h = lhs_h.max(self.last_height) + 1;
                self.check_height(lhs_h)?;
                self.expect(&Token::RBracket)?;
                lhs = SqlExpr::Func {
                    name: "PG_ARRAY_INDEX".to_owned(),
                    args: vec![lhs, idx],
                    arg0_str_span: None,
                };
            } else if self.eat_kw("COLLATE") {
                chain += 1;
                self.enter_chain_step(chain)?;
                let _ = self.parse_ident()?;
                if self.consume_if(&Token::Dot) {
                    let _ = self.parse_ident()?;
                }
            } else {
                break;
            }
        }
        self.last_height = lhs_h;
        Ok(lhs)
    }

    #[inline(never)]
    pub(super) fn parse_case(&mut self) -> Result<SqlExpr> {
        self.with_depth(|p| {
            let mut max_h = 0usize;
            let operand = if p.is_kw("WHEN") {
                None
            } else {
                let op = p.parse_expr()?;
                max_h = max_h.max(p.last_height);
                Some(Box::new(op))
            };
            let mut branches = Vec::new();
            while p.eat_kw("WHEN") {
                let cond = p.parse_expr()?;
                max_h = max_h.max(p.last_height);
                p.expect_kw("THEN")?;
                let val = p.parse_expr()?;
                max_h = max_h.max(p.last_height);
                branches.push((cond, val));
            }
            if branches.is_empty() {
                return Err(p.err("CASE requires at least one WHEN ... THEN branch"));
            }
            let else_expr = if p.eat_kw("ELSE") {
                let el = p.parse_expr()?;
                max_h = max_h.max(p.last_height);
                Some(Box::new(el))
            } else {
                None
            };
            p.expect_kw("END")?;
            p.check_height(max_h + 1)?;
            Ok(SqlExpr::Case {
                operand,
                branches,
                else_expr,
            })
        })
    }
}
