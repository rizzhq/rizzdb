//! SQL `PREPARE name [(types)] AS stmt` and `EXECUTE name [(args)]` parsing and constant
//! parameter binding.

#![deny(
    clippy::indexing_slicing,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::arithmetic_side_effects
)]

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use rizzdb_core::{CoercionContext, DataType, DepthBudget, Error, QueryErrorKind, Result, Value};

use super::{Parser, SqlExpr, SqlTypeName};
use crate::CatalogLookup;
use crate::bound::finalize_expr;
use crate::coercion::TypeCoercer;
use crate::ir::{BindMode, BindScope, ScopeId, SqlBinder, TypedExpr};
use crate::lexer::{Token, tokenize_spanned_with_limit};
use crate::limits::Limit;

/// Parsed SQL `PREPARE name [(type, ...)] AS <body_sql>` command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedPrepare {
    /// Statement name (unquoted folded to ASCII lowercase; double-quoted exact case).
    pub name: String,
    /// Declared parameter types (`None` represents SQL `UNKNOWN`, inferred from context).
    pub param_types: Vec<Option<SqlTypeName>>,
    /// Raw SQL text of the preparable statement following `AS`.
    pub body_sql: String,
}

/// One parsed argument expression in SQL `EXECUTE name (arg, ...)`.
#[derive(Clone, Debug)]
pub struct ExecuteArg(SqlExpr);

impl ExecuteArg {
    /// Whether this argument is a bare `NULL` literal.
    #[must_use]
    pub fn is_null_literal(&self) -> bool {
        matches!(self.0, SqlExpr::Literal(Value::Null))
    }

    /// Returns the raw text if this argument is a bare untyped string literal (`'...'`).
    #[must_use]
    pub fn as_untyped_text_literal(&self) -> Option<&str> {
        match &self.0 {
            SqlExpr::Literal(Value::Text(s)) => Some(s),
            _ => None,
        }
    }

    /// Validates and binds this argument expression against `catalog` and `target` using
    /// PostgreSQL 19 `EXPR_KIND_EXECUTE_PARAMETER` SQLSTATEs.
    pub fn bind<C: CatalogLookup>(&self, catalog: &C, target: DataType) -> Result<TypedExpr> {
        bind_execute_param_expr(catalog, &self.0, target)
    }
}

/// Parsed SQL `EXECUTE name [(arg_expr, ...)]` command.
#[derive(Clone, Debug)]
pub struct ParsedExecute {
    /// Statement name (unquoted folded to ASCII lowercase; double-quoted exact case).
    pub name: String,
    /// Parameter argument expressions.
    pub args: Vec<ExecuteArg>,
}

fn new_parser(sql: &str, max_tokens: usize) -> Result<Parser<'_>> {
    let spanned = tokenize_spanned_with_limit(sql, max_tokens.min(Limit::Tokens.max()))?;
    let (tokens, spans): (Vec<_>, Vec<_>) =
        spanned.into_iter().map(|(tok, s, e)| (tok, (s, e))).unzip();
    Ok(Parser {
        sql,
        tokens,
        spans,
        pos: 0,
        depth: DepthBudget::new(Limit::ExprDepth.max()),
        last_height: 0,
        select_max_height: 0,
        nodes: 0,
        total_ctes: 0,
    })
}

/// Parses a SQL `PREPARE name [(types)] AS stmt` command.
///
/// Recognizes `PREPARE TRANSACTION 'gid'` and rejects it with SQLSTATE `0A000`
/// (`Error::Unsupported`) while still allowing a prepared statement named `transaction`
/// (`PREPARE transaction AS SELECT 1`).
pub fn parse_prepare_command(sql: &str, max_tokens: usize) -> Result<ParsedPrepare> {
    let mut p = new_parser(sql, max_tokens)?;
    p.expect_kw("PREPARE")?;
    if matches!(p.peek(), Some(Token::Ident(s)) if s.eq_ignore_ascii_case("TRANSACTION"))
        && !p.peek_next_is_kw("AS")
        && p.peek_next() != Some(&Token::LParen)
    {
        return Err(Error::Unsupported {
            message: "PREPARE TRANSACTION is not supported".to_owned(),
        });
    }
    let name = p.parse_ident()?;
    let mut param_types = Vec::new();
    if p.consume_if(&Token::LParen) {
        if p.peek() == Some(&Token::RParen) {
            return Err(p.err("syntax error at or near \")\""));
        }
        loop {
            if param_types.len() >= Limit::ParamIndex.max() {
                return Err(p.err("too many parameters in PREPARE"));
            }
            if is_unknown_param_type(&mut p) {
                param_types.push(None);
            } else {
                let (ty, _bound) = p.parse_column_sql_type_with_bound()?;
                param_types.push(Some(ty));
            }
            if !p.consume_if(&Token::Comma) {
                break;
            }
        }
        p.expect(&Token::RParen)?;
    }
    p.expect_kw("AS")?;
    let Some(&(body_start, _)) = p.spans.get(p.pos) else {
        return Err(p.err("syntax error at end of PREPARE"));
    };
    let raw_body = sql
        .get(body_start..)
        .ok_or_else(|| p.err("invalid PREPARE body span"))?
        .trim()
        .trim_end_matches(';')
        .trim();
    if raw_body.is_empty() {
        return Err(p.err("syntax error at end of PREPARE"));
    }
    Ok(ParsedPrepare {
        name,
        param_types,
        body_sql: raw_body.to_owned(),
    })
}

fn is_unknown_param_type(p: &mut Parser<'_>) -> bool {
    if matches!(p.peek(), Some(Token::Ident(s)) if s.eq_ignore_ascii_case("UNKNOWN"))
        && matches!(p.peek_next(), Some(Token::Comma | Token::RParen))
    {
        p.bump();
        return true;
    }
    if matches!(p.peek(), Some(Token::Ident(s)) if s.eq_ignore_ascii_case("PG_CATALOG"))
        && p.peek_next() == Some(&Token::Dot)
        && matches!(
            p.tokens.get(p.pos.saturating_add(2)),
            Some(Token::Ident(s)) if s.eq_ignore_ascii_case("UNKNOWN")
        )
        && matches!(
            p.tokens.get(p.pos.saturating_add(3)),
            Some(Token::Comma | Token::RParen)
        )
    {
        p.bump();
        p.bump();
        p.bump();
        return true;
    }
    false
}

/// Parses a SQL `EXECUTE name [(arg_expr, ...)]` command.
pub fn parse_execute_command(sql: &str, max_tokens: usize) -> Result<ParsedExecute> {
    let mut p = new_parser(sql, max_tokens)?;
    p.expect_kw("EXECUTE")?;
    let name = p.parse_ident()?;
    let mut args = Vec::new();
    if p.consume_if(&Token::LParen) {
        if p.peek() == Some(&Token::RParen) {
            return Err(p.err("syntax error at or near \")\""));
        }
        loop {
            if args.len() >= Limit::ParamIndex.max() {
                return Err(p.err("too many parameters in EXECUTE"));
            }
            if matches!(p.peek(), Some(Token::Ident(s)) if s.eq_ignore_ascii_case("DEFAULT"))
                && matches!(p.peek_next(), Some(Token::Comma | Token::RParen))
            {
                return Err(p.err("DEFAULT is not allowed in this context"));
            }
            args.push(ExecuteArg(p.parse_expr()?));
            if !p.consume_if(&Token::Comma) {
                break;
            }
        }
        p.expect(&Token::RParen)?;
    }
    let _ = p.consume_if(&Token::Semicolon);
    if !p.is_eof() {
        return Err(p.err(format!("unexpected trailing token {:?}", p.peek())));
    }
    Ok(ParsedExecute { name, args })
}

fn bind_execute_param_expr<C: CatalogLookup>(
    catalog: &C,
    expr: &SqlExpr,
    target: DataType,
) -> Result<TypedExpr> {
    validate_execute_param_expr(expr)?;
    let mut binder = SqlBinder::new(catalog, BindMode::Strict);
    let mut scope = BindScope::new(ScopeId(0));
    let mut typed = TypeCoercer::coerce_expr(binder.bind_expr_lent(expr, &mut scope, &mut [])?);
    finalize_expr(&mut typed, Some(target));
    if !matches!(typed, TypedExpr::Literal(Value::Null, _))
        && let Some(from_ty) = typed.data_type()
        && from_ty != target
        && !DataType::can_coerce(from_ty, target, CoercionContext::Assignment)
    {
        return Err(Error::query_error(
            QueryErrorKind::DatatypeMismatch,
            format!(
                "parameter expression is of type {} but prepared statement expects {}",
                from_ty.pg_type_name(),
                target.pg_type_name()
            ),
        ));
    }
    Ok(typed)
}

// recursion-bounded: parsed SqlExpr height is bounded by parser Limit::ExprDepth
fn validate_execute_param_expr(expr: &SqlExpr) -> Result<()> {
    match expr {
        SqlExpr::Column(c) => Err(Error::UnknownColumnName {
            name: c.column.clone(),
        }),
        SqlExpr::Agg { .. } => Err(Error::query_error(
            QueryErrorKind::GroupingError,
            "aggregate functions are not allowed in EXECUTE parameters",
        )),
        SqlExpr::Window(_) => Err(Error::query_error(
            QueryErrorKind::Syntax,
            "window functions are not allowed in EXECUTE parameters",
        )),
        SqlExpr::ScalarSubquery(_)
        | SqlExpr::Exists { .. }
        | SqlExpr::InSubquery { .. }
        | SqlExpr::ArraySubquery(_) => Err(Error::Unsupported {
            message: "cannot use subquery in EXECUTE parameter".to_owned(),
        }),
        SqlExpr::Param(n) => Err(Error::query_error(
            QueryErrorKind::Syntax,
            format!("there is no parameter ${n}"),
        )),
        _ => {
            let mut res = Ok(());
            expr.for_each_child(|child| {
                if res.is_ok() {
                    res = validate_execute_param_expr(child);
                }
            });
            res
        }
    }
}
