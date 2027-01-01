//! Primary expression, subquery, `CAST`, function call, `WINDOW`, and literal parsing.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use super::*;

pub(super) enum ParsedNumLit {
    Decimal(String),
    Float(f64),
}

impl<'a> Parser<'a> {
    #[inline(never)]
    pub(super) fn parse_paren_subquery(&mut self) -> Result<SqlExpr> {
        let sub = self.parse_select_boxed()?;
        self.expect(&Token::RParen)?;
        self.check_height(self.last_height.saturating_add(1))?;
        Ok(SqlExpr::ScalarSubquery(sub))
    }

    #[inline(never)]
    pub(super) fn parse_exists_expr(&mut self) -> Result<SqlExpr> {
        self.expect(&Token::LParen)?;
        let sub = self.parse_select_boxed()?;
        self.expect(&Token::RParen)?;
        self.check_height(self.last_height.saturating_add(1))?;
        Ok(SqlExpr::Exists {
            subquery: sub,
            negated: false,
        })
    }

    #[inline(never)]
    pub(super) fn parse_row_expr(&mut self) -> Result<SqlExpr> {
        self.pos += 2; // consume ROW and '('
        let mut elems = Vec::new();
        let mut max_h = 0usize;
        if self.peek() != Some(&Token::RParen) {
            loop {
                Limit::Columns.check(elems.len() + 1, || "row constructor".into())?;
                elems.push(self.parse_expr()?);
                max_h = max_h.max(self.last_height);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
        }
        self.expect(&Token::RParen)?;
        self.check_height(max_h + 1)?;
        Ok(SqlExpr::Row(elems))
    }

    #[inline(never)]
    pub(super) fn parse_array_literal_expr(&mut self) -> Result<SqlExpr> {
        self.pos += 2; // consume ARRAY and '['
        let mut args = Vec::new();
        let mut max_h = 0usize;
        if self.peek() != Some(&Token::RBracket) {
            loop {
                args.push(self.parse_expr()?);
                max_h = max_h.max(self.last_height);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
        }
        self.expect(&Token::RBracket)?;
        self.check_height(max_h + 1)?;
        Ok(SqlExpr::Func {
            name: "PG_ARRAY".to_owned(),
            args,
            arg0_str_span: None,
        })
    }

    #[inline(never)]
    pub(super) fn parse_array_subquery_expr(&mut self) -> Result<SqlExpr> {
        self.pos += 2; // consume ARRAY and '('
        let sub = self.parse_select()?;
        self.expect(&Token::RParen)?;
        self.check_height(self.last_height.saturating_add(1))?;
        Ok(SqlExpr::ArraySubquery(Box::new(sub)))
    }

    #[inline(never)]
    pub(super) fn parse_match_against_expr(&mut self) -> Result<SqlExpr> {
        self.pos += 2; // consume MATCH and '('
        let mut args = Vec::new();
        loop {
            args.push(SqlExpr::Column(self.parse_col_ref()?));
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        self.expect_kw("AGAINST")?;
        self.expect(&Token::LParen)?;
        let query_expr = self.parse_expr()?;
        let h = self.last_height.max(1) + 1;
        self.expect(&Token::RParen)?;
        self.check_height(h)?;
        args.push(query_expr);
        Ok(SqlExpr::Func {
            name: "FTS_MATCH_COLS".to_owned(),
            args,
            arg0_str_span: None,
        })
    }

    #[inline(never)]
    pub(super) fn parse_cast_expr(&mut self) -> Result<SqlExpr> {
        self.pos += 2;
        let save = self.pos;
        if let Some(dec) = self.try_take_decimal_text()
            && self.eat_kw("AS")
        {
            if let Some(after_num) = self.is_bare_numeric_at(self.pos)
                && self.tokens.get(after_num) == Some(&Token::RParen)
            {
                self.pos = after_num + 1;
                self.last_height = 1;
                return Ok(SqlExpr::Literal(Value::parse_decimal_untyped(&dec)?));
            }
            let (sql_ty, bound) = self.parse_sql_type_base_with_bound()?;
            if self.peek() == Some(&Token::LBracket) {
                self.pos = save;
            } else {
                self.expect(&Token::RParen)?;
                if let SqlTypeName::Builtin(data_type) = sql_ty {
                    if let Some(val) = data_type.parse_decimal_literal(&dec)? {
                        self.last_height = 1;
                        return Ok(SqlExpr::Literal(val));
                    }
                    if data_type == DataType::Float64 {
                        self.last_height = 1;
                        return Ok(SqlExpr::Literal(Value::float(self.parse_finite_f64(&dec)?)));
                    }
                    if data_type == DataType::Float32 {
                        self.last_height = 1;
                        return Ok(SqlExpr::Literal(Value::float32(
                            self.parse_finite_f32(&dec)?,
                        )));
                    }
                    self.last_height = 2;
                    return Ok(SqlExpr::Cast {
                        expr: Box::new(SqlExpr::Literal(Value::parse_decimal_untyped(&dec)?)),
                        target: SqlCastTarget::Builtin(rizzdb_core::CastTarget::scalar_bounded(
                            data_type, bound,
                        )),
                    });
                }
                let SqlTypeName::UserDefined { name, .. } = sql_ty else {
                    unreachable!()
                };
                self.last_height = 2;
                return Ok(SqlExpr::Cast {
                    expr: Box::new(SqlExpr::Literal(Value::parse_decimal_untyped(&dec)?)),
                    target: SqlCastTarget::UserDefined {
                        name: Box::new(name),
                        array_dims: 0,
                    },
                });
            }
        }
        self.pos = save;
        if let Some(f) = self.try_take_float_value()
            && self.eat_kw("AS")
            && let Ok((
                SqlTypeName::Builtin(data_type @ (DataType::Float32 | DataType::Float64)),
                None,
            )) = self.parse_sql_type_base_with_bound()
            && self.peek() == Some(&Token::RParen)
        {
            self.pos += 1;
            self.last_height = 1;
            return match data_type {
                DataType::Float64 => Ok(SqlExpr::Literal(Value::float(f))),
                DataType::Float32 => {
                    Ok(SqlExpr::Literal(Value::float32(Self::cast_f64_to_f32(f)?)))
                }
                _ => unreachable!(),
            };
        }
        self.pos = save;
        let expr = self.parse_expr()?;
        let h = self.last_height + 1;
        self.expect_kw("AS")?;
        let is_regclass = self.is_kw("REGCLASS")
            || (self.is_kw("PG_CATALOG")
                && self.tokens.get(self.pos + 1) == Some(&Token::Dot)
                && matches!(
                    self.tokens.get(self.pos + 2),
                    Some(Token::Ident(s)) if s.eq_ignore_ascii_case("REGCLASS")
                ));
        let is_regtype = self.is_kw("REGTYPE")
            || (self.is_kw("PG_CATALOG")
                && self.tokens.get(self.pos + 1) == Some(&Token::Dot)
                && matches!(
                    self.tokens.get(self.pos + 2),
                    Some(Token::Ident(s)) if s.eq_ignore_ascii_case("REGTYPE")
                ));
        let is_bare_numeric = ((self.is_kw("NUMERIC") || self.is_kw("DECIMAL"))
            && self.peek_next() != Some(&Token::LParen))
            || (self.is_kw("PG_CATALOG")
                && self.tokens.get(self.pos + 1) == Some(&Token::Dot)
                && matches!(
                    self.tokens.get(self.pos + 2),
                    Some(Token::Ident(s))
                        if s.eq_ignore_ascii_case("NUMERIC") || s.eq_ignore_ascii_case("DECIMAL")
                )
                && self.tokens.get(self.pos + 3) != Some(&Token::LParen));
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
        self.expect(&Token::RParen)?;
        self.check_height(h)?;
        if (is_regclass || is_regtype) && array_dims == 0 {
            return Ok(SqlExpr::Func {
                name: if is_regclass {
                    "PG_REGCLASS".to_owned()
                } else {
                    "PG_REGTYPE".to_owned()
                },
                args: vec![expr],
                arg0_str_span: None,
            });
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
            && let SqlExpr::Func { name, .. } = &expr
            && name == "PG_ARRAY"
        {
            self.bump_nodes(count_array_cast_leaves(&expr, array_dims))?;
        }
        Ok(apply_cast_target(expr, target))
    }

    #[inline(never)]
    pub(super) fn parse_extract_expr(&mut self) -> Result<SqlExpr> {
        self.pos += 2;
        let field = self.parse_ident()?;
        self.expect_kw("FROM")?;
        let source = self.parse_expr()?;
        let h = self.last_height.max(1) + 1;
        self.expect(&Token::RParen)?;
        self.check_height(h)?;
        Ok(SqlExpr::Func {
            name: "EXTRACT".to_owned(),
            args: vec![SqlExpr::Literal(Value::text(&field)), source],
            arg0_str_span: None,
        })
    }

    #[inline(never)]
    pub(super) fn parse_call_expr(&mut self, name: String) -> Result<SqlExpr> {
        if let Some(base_func) = parse_agg_func_name(&name) {
            self.pos += 2; // consume func name and '('
            if matches!(base_func, AggFunc::PercentileCont | AggFunc::PercentileDisc) {
                if self.eat_kw("DISTINCT") {
                    return Err(self.err(format!(
                        "DISTINCT is not supported with ordered-set aggregate {}",
                        base_func.name()
                    )));
                }
                let frac = self.parse_expr()?;
                let mut h = self.last_height + 1;
                self.expect(&Token::RParen)?;
                self.expect_kw("WITHIN")?;
                self.expect_kw("GROUP")?;
                self.expect(&Token::LParen)?;
                self.expect_kw("ORDER")?;
                self.expect_kw("BY")?;
                let order_expr = self.parse_expr()?;
                h = h.max(self.last_height + 1);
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
                    is_desc
                };
                if self.consume_if(&Token::Comma) {
                    return Err(self.err(format!(
                        "{} WITHIN GROUP accepts exactly one ORDER BY expression",
                        base_func.name()
                    )));
                }
                self.expect(&Token::RParen)?;
                let filter = self.parse_optional_filter(&mut h)?;
                if self.eat_kw("OVER") {
                    return Err(Error::Unsupported {
                        message: format!(
                            "ordered-set aggregate {} cannot be used with OVER",
                            base_func.name()
                        ),
                    });
                }
                self.check_height(h)?;
                return Ok(SqlExpr::Agg {
                    func: base_func,
                    arg: Some(Box::new(order_expr.clone())),
                    delim: Some(Box::new(frac)),
                    filter,
                    order_by: Some(Box::new(vec![(
                        order_expr,
                        Order::new(is_desc, nulls_first),
                    )])),
                });
            }
            let distinct = self.eat_kw("DISTINCT");
            let func = if distinct {
                base_func.distinct()
            } else {
                base_func
            };
            let (arg, delim, mut h) = if func == AggFunc::Count && self.consume_if(&Token::Star) {
                (None, None, 1)
            } else if matches!(base_func, AggFunc::StringAgg | AggFunc::JsonbObjectAgg) {
                let val_expr = self.parse_expr()?;
                let mut mh = self.last_height;
                self.expect(&Token::Comma)?;
                let delim_expr = self.parse_expr()?;
                mh = mh.max(self.last_height);
                (Some(Box::new(val_expr)), Some(Box::new(delim_expr)), mh + 1)
            } else {
                let e = self.parse_expr()?;
                (Some(Box::new(e)), None, self.last_height + 1)
            };
            let order_by = if self.eat_kw("ORDER") {
                self.expect_kw("BY")?;
                let mut obs = Vec::new();
                loop {
                    let oe = self.parse_expr()?;
                    h = h.max(self.last_height + 1);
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
                        is_desc
                    };
                    obs.push((oe, Order::new(is_desc, nulls_first)));
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                Some(Box::new(obs))
            } else {
                None
            };
            self.expect(&Token::RParen)?;
            let filter = self.parse_optional_filter(&mut h)?;
            if self.eat_kw("OVER") {
                if order_by.is_some() {
                    return Err(
                        self.err("aggregate ORDER BY is not supported with OVER window clause")
                    );
                }
                let over = self.parse_window_over(&mut h)?;
                self.check_height(h)?;
                let mut args = Vec::new();
                if let Some(a) = arg {
                    args.push(*a);
                }
                if let Some(d) = delim {
                    args.push(*d);
                }
                return Ok(SqlExpr::Window(Box::new(SqlWindowCall {
                    func_name: name.to_ascii_uppercase(),
                    distinct,
                    args,
                    filter,
                    over,
                })));
            }
            self.check_height(h)?;
            return Ok(SqlExpr::Agg {
                func,
                arg,
                delim,
                filter,
                order_by,
            });
        }
        self.pos += 2; // consume func name and '('
        let upper = name.to_ascii_uppercase();
        let mut args = Vec::new();
        let mut max_h = 0usize;
        let mut arg0_str_span = None;
        if upper == "MAKE_INTERVAL" && self.peek() != Some(&Token::RParen) {
            let mut slots: [Option<SqlExpr>; 7] = [None, None, None, None, None, None, None];
            let mut pos_idx = 0usize;
            let mut seen_named = false;
            loop {
                let is_named = matches!(self.peek(), Some(Token::Ident(_)))
                    && self.tokens.get(self.pos + 1) == Some(&Token::Eq)
                    && self.tokens.get(self.pos + 2) == Some(&Token::Gt);
                if is_named {
                    let param = self.parse_ident()?;
                    self.pos += 2; // consume '=' and '>'
                    seen_named = true;
                    let slot = match param.to_ascii_lowercase().as_str() {
                        "years" => 0,
                        "months" => 1,
                        "weeks" => 2,
                        "days" => 3,
                        "hours" => 4,
                        "mins" => 5,
                        "secs" => 6,
                        other => {
                            return Err(
                                self.err(format!("MAKE_INTERVAL has no parameter named {other:?}"))
                            );
                        }
                    };
                    if slots[slot].is_some() {
                        return Err(self.err(format!(
                            "parameter {param:?} specified more than once in MAKE_INTERVAL"
                        )));
                    }
                    slots[slot] = Some(self.parse_expr()?);
                    max_h = max_h.max(self.last_height);
                } else {
                    if seen_named {
                        return Err(self.err(
                            "positional argument cannot follow named argument in MAKE_INTERVAL",
                        ));
                    }
                    if pos_idx >= 7 {
                        return Err(self.err("MAKE_INTERVAL accepts at most 7 arguments"));
                    }
                    slots[pos_idx] = Some(self.parse_expr()?);
                    pos_idx += 1;
                    max_h = max_h.max(self.last_height);
                }
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            for (idx, slot) in slots.into_iter().enumerate() {
                args.push(slot.unwrap_or_else(|| {
                    if idx == 6 {
                        SqlExpr::Literal(Value::float(0.0))
                    } else {
                        SqlExpr::Literal(Value::Int32(0))
                    }
                }));
            }
        } else if self.peek() != Some(&Token::RParen) {
            loop {
                let arg_start = self.pos;
                args.push(self.parse_expr()?);
                if args.len() == 1 && matches!(upper.as_str(), "NEXTVAL" | "CURRVAL" | "SETVAL") {
                    arg0_str_span = self.sole_str_span(arg_start, self.pos);
                }
                max_h = max_h.max(self.last_height);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
        }
        self.expect(&Token::RParen)?;
        let mut h = max_h + 1;
        let filter = self.parse_optional_filter(&mut h)?;
        if self.eat_kw("OVER") {
            let over = self.parse_window_over(&mut h)?;
            self.check_height(h)?;
            return Ok(SqlExpr::Window(Box::new(SqlWindowCall {
                func_name: upper,
                distinct: false,
                args,
                filter,
                over,
            })));
        }
        if filter.is_some() {
            return Err(self.err(format!(
                "FILTER is only supported on aggregate functions, not {upper}"
            )));
        }
        self.check_height(h)?;
        Ok(SqlExpr::Func {
            name: upper,
            args,
            arg0_str_span,
        })
    }

    pub(super) fn parse_optional_filter(
        &mut self,
        max_h: &mut usize,
    ) -> Result<Option<Box<SqlExpr>>> {
        if !self.eat_kw("FILTER") {
            return Ok(None);
        }
        self.expect(&Token::LParen)?;
        self.expect_kw("WHERE")?;
        let pred = self.parse_expr()?;
        *max_h = (*max_h).max(self.last_height + 1);
        self.expect(&Token::RParen)?;
        Ok(Some(Box::new(pred)))
    }

    pub(super) fn parse_window_over(&mut self, max_h: &mut usize) -> Result<SqlWindowOver> {
        if self.consume_if(&Token::LParen) {
            let spec = self.parse_window_spec_height(max_h)?;
            self.expect(&Token::RParen)?;
            Ok(SqlWindowOver::Inline(Box::new(spec)))
        } else {
            let wname = self.parse_ident()?;
            Ok(SqlWindowOver::Named(wname))
        }
    }

    #[inline(never)]
    pub(super) fn parse_window_clause(&mut self) -> Result<Vec<(String, SqlWindowSpec)>> {
        let mut windows = Vec::new();
        loop {
            Limit::Windows.check(windows.len() + 1, || "WINDOW clause".into())?;
            self.bump_nodes(1)?;
            let wname = self.parse_ident()?;
            self.expect_kw("AS")?;
            self.expect(&Token::LParen)?;
            let spec = self.parse_window_spec()?;
            self.expect(&Token::RParen)?;
            windows.push((wname, spec));
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        Ok(windows)
    }

    #[inline(never)]
    pub(super) fn parse_window_spec(&mut self) -> Result<SqlWindowSpec> {
        let mut h = 1usize;
        let spec = self.parse_window_spec_height(&mut h)?;
        self.check_height(h)?;
        Ok(spec)
    }

    pub(super) fn parse_window_spec_height(&mut self, max_h: &mut usize) -> Result<SqlWindowSpec> {
        let base_window = if matches!(self.peek(), Some(Token::Ident(_) | Token::QuotedIdent(_)))
            && !self.is_kw("PARTITION")
            && !self.is_kw("ORDER")
            && !self.is_kw("ROWS")
            && !self.is_kw("RANGE")
            && !self.is_kw("GROUPS")
        {
            Some(self.parse_ident()?)
        } else {
            None
        };
        let mut partition_by = Vec::new();
        if self.eat_kw("PARTITION") {
            self.expect_kw("BY")?;
            loop {
                let e = self.parse_expr()?;
                *max_h = (*max_h).max(self.last_height + 1);
                partition_by.push(e);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
        }
        let mut order_by = Vec::new();
        if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            loop {
                let e = self.parse_expr()?;
                *max_h = (*max_h).max(self.last_height + 1);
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
                    is_desc
                };
                order_by.push((e, Order::new(is_desc, nulls_first)));
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
        }
        let frame = if self.eat_kw("ROWS") {
            Some(self.parse_window_frame(crate::ir::WindowFrameUnits::Rows, max_h)?)
        } else if self.eat_kw("RANGE") {
            Some(self.parse_window_frame(crate::ir::WindowFrameUnits::Range, max_h)?)
        } else if self.eat_kw("GROUPS") {
            Some(self.parse_window_frame(crate::ir::WindowFrameUnits::Groups, max_h)?)
        } else {
            None
        };
        Ok(SqlWindowSpec {
            base_window,
            partition_by,
            order_by,
            frame,
        })
    }

    pub(super) fn parse_window_frame(
        &mut self,
        units: crate::ir::WindowFrameUnits,
        max_h: &mut usize,
    ) -> Result<SqlWindowFrame> {
        let (start, end) = if self.eat_kw("BETWEEN") {
            let start = self.parse_window_frame_bound(max_h)?;
            self.expect_kw("AND")?;
            let end = self.parse_window_frame_bound(max_h)?;
            (start, end)
        } else {
            let start = self.parse_window_frame_bound(max_h)?;
            (start, SqlWindowFrameBound::CurrentRow)
        };
        Ok(SqlWindowFrame { units, start, end })
    }

    pub(super) fn parse_window_frame_bound(
        &mut self,
        max_h: &mut usize,
    ) -> Result<SqlWindowFrameBound> {
        if self.eat_kw("UNBOUNDED") {
            if self.eat_kw("PRECEDING") {
                return Ok(SqlWindowFrameBound::UnboundedPreceding);
            }
            if self.eat_kw("FOLLOWING") {
                return Ok(SqlWindowFrameBound::UnboundedFollowing);
            }
            return Err(self.err("expected PRECEDING or FOLLOWING after UNBOUNDED"));
        }
        if self.eat_kw("CURRENT") {
            self.expect_kw("ROW")?;
            return Ok(SqlWindowFrameBound::CurrentRow);
        }
        let offset = self.with_depth(Self::parse_concat)?;
        *max_h = (*max_h).max(self.last_height + 1);
        if self.eat_kw("PRECEDING") {
            Ok(SqlWindowFrameBound::Preceding(Box::new(offset)))
        } else if self.eat_kw("FOLLOWING") {
            Ok(SqlWindowFrameBound::Following(Box::new(offset)))
        } else {
            Err(self.err("expected PRECEDING or FOLLOWING after window frame offset"))
        }
    }

    #[inline(never)]
    pub(super) fn parse_column_primary(&mut self) -> Result<SqlExpr> {
        let col_ref = self.parse_col_ref()?;
        if self.consume_if(&Token::Dot) {
            // 3+ part dot path: `alias.json_col.key1[.key2...]` (docs/internals/indexes-and-segments.md).
            let mut segs = vec![self.parse_ident()?];
            while self.consume_if(&Token::Dot) {
                segs.push(self.parse_ident()?);
            }
            let path = segs.join(".");
            self.last_height = 2;
            return Ok(SqlExpr::Func {
                name: "JSON_TEXT".to_owned(),
                args: vec![
                    SqlExpr::Column(col_ref),
                    SqlExpr::Literal(Value::text(&path)),
                ],
                arg0_str_span: None,
            });
        }
        self.last_height = 1;
        Ok(SqlExpr::Column(col_ref))
    }

    #[inline(never)]
    pub(super) fn parse_trim_expr(&mut self) -> Result<SqlExpr> {
        self.pos += 2; // consume TRIM and '('
        let func_name = if self.eat_kw("LEADING") {
            "LTRIM"
        } else if self.eat_kw("TRAILING") {
            "RTRIM"
        } else if self.eat_kw("BOTH") {
            "BTRIM"
        } else {
            let first = self.parse_expr()?;
            let first_h = self.last_height;
            if self.eat_kw("FROM") {
                let target = self.parse_expr()?;
                let h = first_h.max(self.last_height) + 1;
                self.expect(&Token::RParen)?;
                self.check_height(h)?;
                return Ok(SqlExpr::Func {
                    name: "BTRIM".to_owned(),
                    args: vec![target, first],
                    arg0_str_span: None,
                });
            }
            let mut args = vec![first];
            let mut max_h = first_h;
            if self.consume_if(&Token::Comma) {
                args.push(self.parse_expr()?);
                max_h = max_h.max(self.last_height);
            }
            self.expect(&Token::RParen)?;
            self.check_height(max_h + 1)?;
            return Ok(SqlExpr::Func {
                name: "TRIM".to_owned(),
                args,
                arg0_str_span: None,
            });
        };
        let mut max_h = 0usize;
        let chars = if self.eat_kw("FROM") {
            None
        } else {
            let ch = self.parse_expr()?;
            max_h = max_h.max(self.last_height);
            self.expect_kw("FROM")?;
            Some(ch)
        };
        let target = self.parse_expr()?;
        max_h = max_h.max(self.last_height);
        self.expect(&Token::RParen)?;
        self.check_height(max_h + 1)?;
        let args = match chars {
            Some(ch) => vec![target, ch],
            None => vec![target],
        };
        Ok(SqlExpr::Func {
            name: func_name.to_owned(),
            args,
            arg0_str_span: None,
        })
    }

    #[inline(never)]
    pub(super) fn parse_substring_expr(&mut self) -> Result<SqlExpr> {
        self.pos += 2; // consume SUBSTRING and '('
        let source = self.parse_expr()?;
        let mut max_h = self.last_height;
        if self.eat_kw("FROM") {
            let start = self.parse_expr()?;
            max_h = max_h.max(self.last_height);
            let mut args = vec![source, start];
            if self.eat_kw("FOR") {
                args.push(self.parse_expr()?);
                max_h = max_h.max(self.last_height);
            }
            self.expect(&Token::RParen)?;
            self.check_height(max_h + 1)?;
            return Ok(SqlExpr::Func {
                name: "SUBSTRING".to_owned(),
                args,
                arg0_str_span: None,
            });
        }
        let mut args = vec![source];
        while self.consume_if(&Token::Comma) {
            args.push(self.parse_expr()?);
            max_h = max_h.max(self.last_height);
        }
        self.expect(&Token::RParen)?;
        self.check_height(max_h + 1)?;
        Ok(SqlExpr::Func {
            name: "SUBSTRING".to_owned(),
            args,
            arg0_str_span: None,
        })
    }

    pub(super) fn parse_primary(&mut self) -> Result<SqlExpr> {
        self.bump_nodes(1)?;
        if self.consume_if(&Token::LParen) {
            if self.is_kw("SELECT") || self.is_kw("WITH") || self.is_kw("VALUES") {
                return self.parse_paren_subquery();
            }
            let inner = self.parse_expr()?;
            if self.consume_if(&Token::Comma) {
                let mut max_h = self.last_height;
                let mut elems = vec![inner];
                loop {
                    Limit::Columns.check(elems.len() + 1, || "row constructor".into())?;
                    elems.push(self.parse_expr()?);
                    max_h = max_h.max(self.last_height);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                self.check_height(max_h + 1)?;
                return Ok(SqlExpr::Row(elems));
            }
            self.expect(&Token::RParen)?;
            return Ok(inner);
        }
        if self.eat_kw("EXISTS") {
            return self.parse_exists_expr();
        }
        if self.eat_kw("CASE") {
            return self.parse_case();
        }
        if self.is_kw("ROW") && self.peek_next() == Some(&Token::LParen) {
            return self.parse_row_expr();
        }
        if self.is_kw("ARRAY") && self.peek_next() == Some(&Token::LBracket) {
            return self.parse_array_literal_expr();
        }
        if self.is_kw("ARRAY") && self.peek_next() == Some(&Token::LParen) {
            return self.parse_array_subquery_expr();
        }
        if self.is_kw("MATCH") && self.peek_next() == Some(&Token::LParen) {
            return self.parse_match_against_expr();
        }
        if self.is_kw("CAST") && self.peek_next() == Some(&Token::LParen) {
            return self.parse_cast_expr();
        }
        if self.is_kw("EXTRACT") && self.peek_next() == Some(&Token::LParen) {
            return self.parse_extract_expr();
        }
        if self.is_kw("POSITION") && self.peek_next() == Some(&Token::LParen) {
            return self.parse_position();
        }
        if self.is_kw("TRIM") && self.peek_next() == Some(&Token::LParen) {
            return self.parse_trim_expr();
        }
        if self.is_kw("SUBSTRING") && self.peek_next() == Some(&Token::LParen) {
            return self.parse_substring_expr();
        }
        for kw in [
            "CURRENT_TIMESTAMP",
            "CURRENT_DATE",
            "CURRENT_USER",
            "SESSION_USER",
            "CURRENT_SCHEMA",
        ] {
            if self.is_kw(kw) && self.peek_next() != Some(&Token::LParen) {
                self.pos += 1;
                self.last_height = 1;
                return Ok(SqlExpr::Func {
                    name: kw.to_owned(),
                    args: Vec::new(),
                    arg0_str_span: None,
                });
            }
        }
        if let Some(&Token::Param(idx)) = self.peek() {
            self.pos += 1;
            self.last_height = 1;
            return Ok(SqlExpr::Param(idx));
        }
        if ((self.is_kw("TEXT") || self.is_kw("UUID") || self.is_kw("TIMESTAMPTZ"))
            && matches!(self.peek_next(), Some(Token::Str(_))))
            || ((self.is_kw("TIMESTAMP") || self.is_kw("TIME"))
                && matches!(
                    self.tokens.get(self.pos + 1),
                    Some(Token::Ident(w))
                        if w.eq_ignore_ascii_case("WITH") || w.eq_ignore_ascii_case("WITHOUT")
                )
                && matches!(self.tokens.get(self.pos + 4), Some(Token::Str(_))))
        {
            return self.parse_typed_string_literal();
        }
        if self.is_literal_start() {
            let val = self.parse_literal()?;
            self.last_height = 1;
            return Ok(SqlExpr::Literal(val));
        }
        // Strip optional `pg_catalog.` prefix on built-in function calls (docs/internals/sql-and-types.md).
        if self.is_kw("PG_CATALOG")
            && self.peek_next() == Some(&Token::Dot)
            && matches!(self.tokens.get(self.pos + 2), Some(Token::Ident(_)))
            && self.tokens.get(self.pos + 3) == Some(&Token::LParen)
        {
            self.pos += 2;
        }
        if let Some(Token::Ident(name)) = self.peek()
            && self.peek_next() == Some(&Token::LParen)
        {
            let name = name.clone();
            return self.parse_call_expr(name);
        }
        self.parse_column_primary()
    }

    #[inline(never)]
    pub(super) fn parse_typed_string_literal(&mut self) -> Result<SqlExpr> {
        let dt = if self.is_kw("TIMESTAMP") {
            self.pos += 1;
            let with_tz = self.eat_kw("WITH");
            if !with_tz {
                self.expect_kw("WITHOUT")?;
            }
            self.expect_kw("TIME")?;
            self.expect_kw("ZONE")?;
            if with_tz {
                DataType::Timestamptz
            } else {
                DataType::from_sql_name("TIMESTAMP").expect("TIMESTAMP is a core type")
            }
        } else if self.is_kw("TIME") {
            self.pos += 1;
            let with_tz = self.eat_kw("WITH");
            if !with_tz {
                self.expect_kw("WITHOUT")?;
            }
            self.expect_kw("TIME")?;
            self.expect_kw("ZONE")?;
            if with_tz {
                return Err(Error::Unsupported {
                    message: "TIME WITH TIME ZONE (timetz) is not supported; use TIME WITHOUT TIME ZONE or TIMESTAMPTZ".to_owned(),
                });
            }
            DataType::Time
        } else {
            let Some(Token::Ident(kw)) = self.bump() else {
                unreachable!()
            };
            DataType::from_sql_name(&kw).expect("TEXT, UUID, or TIMESTAMPTZ")
        };
        let Some(Token::Str(s)) = self.bump() else {
            return Err(self.err("expected string literal after type name"));
        };
        self.last_height = 2;
        Ok(SqlExpr::Cast {
            expr: Box::new(SqlExpr::Literal(Value::text(&s))),
            target: SqlCastTarget::Builtin(rizzdb_core::CastTarget::scalar(dt)),
        })
    }

    pub(super) fn try_take_decimal_text(&mut self) -> Option<String> {
        match self.peek() {
            Some(Token::Decimal(_)) => {
                if let Some(Token::Decimal(s)) = self.bump() {
                    Some(s)
                } else {
                    unreachable!()
                }
            }
            Some(Token::Minus) if matches!(self.peek_next(), Some(Token::Decimal(_))) => {
                self.pos += 1;
                if let Some(Token::Decimal(s)) = self.bump() {
                    Some(format!("-{s}"))
                } else {
                    unreachable!()
                }
            }
            _ => None,
        }
    }

    pub(super) fn try_take_float_value(&mut self) -> Option<f64> {
        match self.peek() {
            Some(Token::Float(_)) => {
                if let Some(Token::Float(f)) = self.bump() {
                    Some(f)
                } else {
                    unreachable!()
                }
            }
            Some(Token::Minus) if matches!(self.peek_next(), Some(Token::Float(_))) => {
                self.pos += 1;
                if let Some(Token::Float(f)) = self.bump() {
                    Some(-f)
                } else {
                    unreachable!()
                }
            }
            _ => None,
        }
    }

    pub(super) fn try_take_decimal_or_float(&mut self) -> Option<ParsedNumLit> {
        if let Some(dec) = self.try_take_decimal_text() {
            return Some(ParsedNumLit::Decimal(dec));
        }
        self.try_take_float_value().map(ParsedNumLit::Float)
    }

    pub(super) fn parse_finite_f64(&self, text: &str) -> Result<f64> {
        let f: f64 = text
            .parse()
            .map_err(|_| self.err(format!("invalid float literal {text:?}")))?;
        if !f.is_finite() {
            return Err(self.err(format!("float literal {text:?} out of range")));
        }
        Ok(f)
    }

    pub(super) fn parse_finite_f32(&self, text: &str) -> Result<f32> {
        let f: f32 = text
            .parse()
            .map_err(|_| self.err(format!("invalid float literal {text:?}")))?;
        if !f.is_finite() {
            return Err(Error::NumericOverflow);
        }
        Ok(f)
    }

    #[allow(clippy::cast_possible_truncation)]
    pub(super) fn cast_f64_to_f32(f: f64) -> Result<f32> {
        let y = f as f32;
        if f.is_finite() && !y.is_finite() {
            return Err(Error::NumericOverflow);
        }
        Ok(y)
    }

    pub(super) fn is_literal_start(&self) -> bool {
        match self.peek() {
            Some(
                Token::Int(_) | Token::Float(_) | Token::Decimal(_) | Token::Str(_) | Token::Minus,
            ) => true,
            Some(Token::Ident(s)) => {
                s.eq_ignore_ascii_case("NULL")
                    || s.eq_ignore_ascii_case("TRUE")
                    || s.eq_ignore_ascii_case("FALSE")
                    || ((s.eq_ignore_ascii_case("DECIMAL")
                        || s.eq_ignore_ascii_case("NUMERIC")
                        || s.eq_ignore_ascii_case("DATE")
                        || s.eq_ignore_ascii_case("TIMESTAMP")
                        || s.eq_ignore_ascii_case("TIME")
                        || s.eq_ignore_ascii_case("INTERVAL")
                        || s.eq_ignore_ascii_case("BOOL")
                        || s.eq_ignore_ascii_case("BOOLEAN")
                        || s.eq_ignore_ascii_case("TEXT")
                        || s.eq_ignore_ascii_case("JSON"))
                        && matches!(self.peek_next(), Some(Token::Str(_))))
                    || (s.eq_ignore_ascii_case("INTERVAL")
                        && self.peek_next() == Some(&Token::LParen)
                        && matches!(self.tokens.get(self.pos + 2), Some(Token::Int(_)))
                        && self.tokens.get(self.pos + 3) == Some(&Token::RParen)
                        && matches!(self.tokens.get(self.pos + 4), Some(Token::Str(_))))
            }
            _ => false,
        }
    }

    #[inline(never)]
    pub(super) fn parse_literal(&mut self) -> Result<Value> {
        if self.consume_if(&Token::Minus) {
            return match self.bump() {
                Some(Token::Int(n)) => {
                    const I32_MIN_ABS: u64 = i32::MIN.unsigned_abs() as u64;
                    const I64_MIN_ABS: u64 = i64::MIN.unsigned_abs();
                    if n == I32_MIN_ABS {
                        Ok(Value::Int32(i32::MIN))
                    } else if let Ok(pos) = i32::try_from(n) {
                        Ok(Value::Int32(-pos))
                    } else if n == I64_MIN_ABS {
                        Ok(Value::Int64(i64::MIN))
                    } else if let Ok(pos) = i64::try_from(n) {
                        Ok(Value::Int64(-pos))
                    } else {
                        Value::decimal(-i128::from(n), 0)
                    }
                }
                Some(Token::Float(f)) => Ok(Value::float(-f)),
                Some(Token::Decimal(s)) => Value::parse_decimal_untyped_signed(&s, true),
                other => Err(self.err(format!("expected number after '-', found {other:?}"))),
            };
        }
        if self.eat_kw("NULL") {
            return Ok(Value::Null);
        }
        if self.eat_kw("TRUE") {
            return Ok(Value::Bool(true));
        }
        if self.eat_kw("FALSE") {
            return Ok(Value::Bool(false));
        }
        if (self.is_kw("DECIMAL") || self.is_kw("NUMERIC"))
            && matches!(self.peek_next(), Some(Token::Str(_)))
        {
            self.pos += 1;
            let Some(Token::Str(s)) = self.bump() else {
                unreachable!()
            };
            return Value::parse_decimal_untyped(&s);
        }
        if (self.is_kw("DATE") || self.is_kw("TIMESTAMP") || self.is_kw("TIME"))
            && matches!(self.peek_next(), Some(Token::Str(_)))
        {
            let Some(Token::Ident(kw)) = self.bump() else {
                unreachable!()
            };
            let Some(Token::Str(s)) = self.bump() else {
                unreachable!()
            };
            let dt = DataType::from_sql_name(&kw).expect("DATE, TIMESTAMP, or TIME");
            return dt.parse_value(&s);
        }
        if self.is_kw("INTERVAL")
            && (matches!(self.peek_next(), Some(Token::Str(_)))
                || (self.peek_next() == Some(&Token::LParen)
                    && matches!(self.tokens.get(self.pos + 2), Some(Token::Int(_)))
                    && self.tokens.get(self.pos + 3) == Some(&Token::RParen)
                    && matches!(self.tokens.get(self.pos + 4), Some(Token::Str(_)))))
        {
            self.pos += 1;
            if self.peek() == Some(&Token::LParen) {
                let _ = self.parse_optional_type_len("interval")?;
            }
            let Some(Token::Str(s)) = self.bump() else {
                unreachable!()
            };
            let fields = self.parse_optional_interval_fields()?;
            if fields.is_some() && self.peek() == Some(&Token::LParen) {
                let _ = self.parse_optional_type_len("interval")?;
            }
            return rizzdb_core::Interval::parse_with_fields(&s, fields).map(Value::Interval);
        }
        if (self.is_kw("BOOL") || self.is_kw("BOOLEAN"))
            && matches!(self.peek_next(), Some(Token::Str(_)))
        {
            self.pos += 1;
            let Some(Token::Str(s)) = self.bump() else {
                unreachable!()
            };
            return DataType::parse_pg_bool(&s).map(Value::Bool);
        }
        if self.is_kw("TEXT") && matches!(self.peek_next(), Some(Token::Str(_))) {
            self.pos += 1;
            let Some(Token::Str(s)) = self.bump() else {
                unreachable!()
            };
            return Ok(Value::text(&s));
        }
        if self.is_kw("JSON") && matches!(self.peek_next(), Some(Token::Str(_))) {
            self.pos += 1;
            let Some(Token::Str(s)) = self.bump() else {
                unreachable!()
            };
            return Ok(Value::Json(Json::parse(&s)?));
        }
        match self.bump() {
            Some(Token::Int(n)) => {
                if let Ok(v) = i32::try_from(n) {
                    Ok(Value::Int32(v))
                } else if let Ok(v) = i64::try_from(n) {
                    Ok(Value::Int64(v))
                } else {
                    Value::decimal(i128::from(n), 0)
                }
            }
            Some(Token::Float(f)) => Ok(Value::float(f)),
            Some(Token::Decimal(s)) => Value::parse_decimal_untyped(&s),
            Some(Token::Str(s)) => Ok(Value::text(&s)),
            other => Err(self.err(format!("expected literal, found {other:?}"))),
        }
    }
}
