//! Recursive-descent SQL parser producing [`Statement`] and [`SqlExpr`] AST nodes.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

mod ast;
mod ddl;
mod expr;
mod primary;
mod query;
#[cfg(test)]
mod tests;
mod type_ddl;

pub use ast::*;

use rizzdb_core::ast::{AggFunc, CmpOp, Order};
use rizzdb_core::{
    CheckConstraint, ColumnTypeBound, DataType, Error, ForeignKeyAction, Json, Result, Value,
};

use crate::ir::{JoinKind, SetOp};
use crate::lexer::{Token, tokenize_spanned};
use crate::limits::Limit;
pub(crate) use crate::utility::{
    AlterAddColumn, AlterSequence, AlterTableOp, AutoSequenceCol, CreateIndex, CreateSequence,
    CreateTable, CreateTableAs, CreateView, ParsedColumnDef, ParsedForeignKey, SequenceOptions,
    SqlTypeName, Utility,
};

/// Parses a single SQL statement (trailing `;` optional) with the default [`Limit::Tokens`]
/// lexer token ceiling.
#[cfg(test)]
pub(crate) fn parse_sql(sql: &str) -> Result<Statement> {
    parse_sql_counting_params(sql, Limit::Tokens.max()).map(|(stmt, _)| stmt)
}

/// Parses a single SQL statement (trailing `;` optional), capping tokenization at
/// `max_tokens` (at most [`Limit::Tokens`]) to bound transient lexer memory, and returns it
/// with the highest positional parameter `$n` it references (0 for none).
pub(crate) fn parse_sql_counting_params(
    sql: &str,
    max_tokens: usize,
) -> Result<(Statement, usize)> {
    #[cfg(feature = "std")]
    let _t = rizzdb_core::profile::timer(rizzdb_core::profile::Phase::Plan);
    let spanned =
        crate::lexer::tokenize_spanned_with_limit(sql, max_tokens.min(Limit::Tokens.max()))?;
    let (tokens, spans): (Vec<_>, Vec<_>) =
        spanned.into_iter().map(|(tok, s, e)| (tok, (s, e))).unzip();
    let param_count = tokens
        .iter()
        .filter_map(|t| match t {
            Token::Param(i) => Some(*i),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    let mut p = Parser {
        sql,
        tokens,
        spans,
        pos: 0,
        depth: rizzdb_core::DepthBudget::new(Limit::ExprDepth.max()),
        last_height: 0,
        select_max_height: 0,
        nodes: 0,
        total_ctes: 0,
    };
    let stmt = p.parse_statement()?;
    p.consume_if(&Token::Semicolon);
    if !p.is_eof() {
        return Err(p.err(format!("unexpected trailing token {:?}", p.peek())));
    }
    Ok((stmt, param_count))
}

/// Parses a standalone SQL expression (used for persisted column `DEFAULT` and table `CHECK`
/// expressions; ADR-0056).
pub(crate) fn parse_sql_expr(expr_sql: &str) -> Result<SqlExpr> {
    let spanned = tokenize_spanned(expr_sql)?;
    let (tokens, spans): (Vec<_>, Vec<_>) =
        spanned.into_iter().map(|(tok, s, e)| (tok, (s, e))).unzip();
    let mut p = Parser {
        sql: expr_sql,
        tokens,
        spans,
        pos: 0,
        depth: rizzdb_core::DepthBudget::new(Limit::ExprDepth.max()),
        last_height: 0,
        select_max_height: 0,
        nodes: 0,
        total_ctes: 0,
    };
    let expr = p.parse_expr()?;
    if !p.is_eof() {
        return Err(p.err(format!("unexpected trailing token {:?}", p.peek())));
    }
    Ok(expr)
}

/// Parses a persisted view definition's `SELECT` query.
pub(crate) fn parse_select_only(sql: &str) -> Result<SelectStmt> {
    let (stmt, _) = parse_sql_counting_params(sql, Limit::Tokens.max())?;
    match stmt {
        Statement::Select(s) => Ok(s),
        _ => Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "view definition must be a SELECT query".to_owned(),
        }),
    }
}

pub(super) struct Parser<'a> {
    sql: &'a str,
    tokens: Vec<Token>,
    spans: Vec<(usize, usize)>,
    pos: usize,
    depth: rizzdb_core::DepthBudget,
    /// Exact AST height of the most recently parsed `SqlExpr` subtree.
    last_height: usize,
    /// Maximum AST height observed inside the active `SelectStmt` (propagated across subqueries).
    select_max_height: usize,
    nodes: usize,
    total_ctes: usize,
}

#[deny(
    clippy::indexing_slicing,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::arithmetic_side_effects
)]
impl<'a> Parser<'a> {
    pub(super) fn slice_tokens(&self, start_idx: usize, end_idx: usize) -> String {
        if start_idx >= end_idx || end_idx > self.spans.len() {
            return String::new();
        }
        let Some(&(s, _)) = self.spans.get(start_idx) else {
            return String::new();
        };
        let Some(last_idx) = end_idx.checked_sub(1) else {
            return String::new();
        };
        let Some(&(_, e)) = self.spans.get(last_idx) else {
            return String::new();
        };
        self.sql
            .get(s..e)
            .map_or_else(String::new, |raw| raw.trim().to_owned())
    }

    /// Returns the byte span of the sole string literal token inside `start_idx..end_idx`, if
    /// exactly one `Token::Str` appears in that range (used by IR view-capture sequence
    /// qualification for `nextval('seq')` / `nextval('seq'::regclass)` / `nextval(('seq'))`).
    pub(super) fn sole_str_span(&self, start_idx: usize, end_idx: usize) -> Option<(u32, u32)> {
        let slice = self.tokens.get(start_idx..end_idx)?;
        let mut found: Option<(u32, u32)> = None;
        for (offset, tok) in slice.iter().enumerate() {
            if matches!(tok, Token::Str(_)) {
                if found.is_some() {
                    return None;
                }
                let idx = start_idx.checked_add(offset)?;
                let &(s, e) = self.spans.get(idx)?;
                found = Some((u32::try_from(s).ok()?, u32::try_from(e).ok()?));
            }
        }
        found
    }

    pub(super) fn is_eof(&self) -> bool {
        self.pos >= self.tokens.len()
    }

    pub(super) fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    pub(super) fn peek_next(&self) -> Option<&Token> {
        self.pos.checked_add(1).and_then(|i| self.tokens.get(i))
    }

    pub(super) fn bump(&mut self) -> Option<Token> {
        let tok = self.tokens.get(self.pos)?.clone();
        self.pos = self.pos.saturating_add(1);
        Some(tok)
    }

    pub(super) fn err(&self, msg: impl Into<String>) -> Error {
        self.err_kind(rizzdb_core::QueryErrorKind::Syntax, msg)
    }

    pub(super) fn err_kind(
        &self,
        kind: rizzdb_core::QueryErrorKind,
        msg: impl Into<String>,
    ) -> Error {
        Error::query_error(kind, msg)
    }

    pub(super) fn is_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Some(Token::Ident(s)) if s.eq_ignore_ascii_case(kw))
    }

    pub(super) fn peek_next_is_kw(&self, kw: &str) -> bool {
        matches!(self.peek_next(), Some(Token::Ident(s)) if s.eq_ignore_ascii_case(kw))
    }

    /// Whether the next token starts a join clause (`[NATURAL] [INNER|LEFT|RIGHT|FULL|CROSS] JOIN`).
    pub(super) fn peek_join_keyword(&self) -> bool {
        ["NATURAL", "INNER", "JOIN", "LEFT", "RIGHT", "FULL", "CROSS"]
            .iter()
            .any(|kw| self.is_kw(kw))
    }

    pub(super) fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.pos = self.pos.saturating_add(1);
            true
        } else {
            false
        }
    }

    pub(super) fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(self.err(format!("expected keyword {kw}, found {:?}", self.peek())))
        }
    }

    pub(super) fn consume_if(&mut self, tok: &Token) -> bool {
        if self.peek() == Some(tok) {
            self.pos = self.pos.saturating_add(1);
            true
        } else {
            false
        }
    }

    pub(super) fn expect(&mut self, tok: &Token) -> Result<()> {
        if self.consume_if(tok) {
            Ok(())
        } else {
            Err(self.err(format!("expected {tok:?}, found {:?}", self.peek())))
        }
    }
}

impl<'a> Parser<'a> {
    /// Parses a SQL identifier using PostgreSQL case-folding rules (ADR-0058 amendment):
    /// unquoted identifiers fold ASCII uppercase to lowercase, while double-quoted identifiers
    /// preserve exact case and reject empty names.
    pub(super) fn parse_ident(&mut self) -> Result<String> {
        match self.bump() {
            Some(Token::Ident(s)) => Ok(s.to_ascii_lowercase()),
            Some(Token::QuotedIdent(s)) => {
                if s.is_empty() {
                    Err(self.err("zero-length delimited identifier"))
                } else {
                    Ok(s)
                }
            }
            other => Err(self.err(format!("expected identifier, found {other:?}"))),
        }
    }

    /// Parses `[schema.]table`, preserving explicit schema qualification (including `public.`)
    /// and the exact case of double-quoted identifiers (ADR-0057, ADR-0058 amendment).
    pub(super) fn parse_table_name(&mut self) -> Result<String> {
        let first = self.parse_ident()?;
        if self.consume_if(&Token::Dot) {
            let second = self.parse_ident()?;
            Ok(format!("{first}.{second}"))
        } else {
            Ok(first)
        }
    }

    pub(super) fn parse_col_ref(&mut self) -> Result<ColRef> {
        let first = self.parse_ident()?;
        if self.consume_if(&Token::Dot) {
            let second = self.parse_ident()?;
            Ok(ColRef {
                table: Some(first),
                column: second,
            })
        } else {
            Ok(ColRef {
                table: None,
                column: first,
            })
        }
    }

    pub(super) fn parse_statement(&mut self) -> Result<Statement> {
        if self.eat_kw("WITH") {
            let (ctes, recursive) = self.parse_with_clause()?;
            if self.eat_kw("UPDATE") {
                return self.parse_update_with_ctes(ctes, recursive);
            }
            if self.eat_kw("DELETE") {
                return self.parse_delete_with_ctes(ctes, recursive);
            }
            let prev_max = self.select_max_height;
            self.select_max_height = 1;
            let res = self.with_depth(|p| p.parse_select_after_with(ctes, recursive));
            let sub_h = self.select_max_height.saturating_add(1);
            self.select_max_height = prev_max.max(sub_h);
            let sel = res?;
            self.check_height(sub_h)?;
            return Ok(Statement::Select(*sel));
        }
        if self.is_kw("SELECT") || self.is_kw("VALUES") || self.peek() == Some(&Token::LParen) {
            Ok(Statement::Select(self.parse_select()?))
        } else if self.eat_kw("EXPLAIN") {
            let analyze = self.eat_kw("ANALYZE");
            let logical = !analyze && self.eat_kw("LOGICAL");
            let query = self.parse_select()?;
            Ok(Statement::Explain {
                logical,
                analyze,
                query,
            })
        } else if self.eat_kw("INSERT") {
            self.parse_insert()
        } else if self.eat_kw("UPDATE") {
            self.parse_update_with_ctes(Vec::new(), false)
        } else if self.eat_kw("DELETE") {
            self.parse_delete_with_ctes(Vec::new(), false)
        } else if self.eat_kw("CREATE") {
            self.parse_create()
        } else if self.eat_kw("DROP") {
            self.parse_drop()
        } else if self.eat_kw("ALTER") {
            self.parse_alter()
        } else if self.eat_kw("TRUNCATE") {
            self.parse_truncate()
        } else if self.eat_kw("CHECKPOINT") {
            Ok(Statement::Utility(Utility::Checkpoint))
        } else if self.eat_kw("COMPACT") {
            self.parse_compact()
        } else if self.eat_kw("ANALYZE") || self.eat_kw("ANALYSE") {
            self.parse_analyze()
        } else if self.eat_kw("BEGIN") {
            self.parse_begin(false)
        } else if self.eat_kw("START") {
            self.parse_begin(true)
        } else if self.eat_kw("COMMIT") || self.eat_kw("END") {
            let _ = self.eat_kw("WORK") || self.eat_kw("TRANSACTION");
            Ok(Statement::Commit)
        } else if self.eat_kw("ROLLBACK") || self.eat_kw("ABORT") {
            let _ = self.eat_kw("WORK") || self.eat_kw("TRANSACTION");
            if self.eat_kw("TO") {
                let _ = self.eat_kw("SAVEPOINT");
                let name = self.parse_savepoint_name()?;
                Ok(Statement::RollbackToSavepoint { name })
            } else {
                Ok(Statement::Rollback)
            }
        } else if self.eat_kw("SAVEPOINT") {
            let name = self.parse_savepoint_name()?;
            Ok(Statement::Savepoint { name })
        } else if self.eat_kw("RELEASE") {
            let _ = self.eat_kw("SAVEPOINT");
            let name = self.parse_savepoint_name()?;
            Ok(Statement::ReleaseSavepoint { name })
        } else {
            Err(self.err(format!("unexpected start of statement: {:?}", self.peek())))
        }
    }

    /// Parses a savepoint identifier, folding unquoted names to ASCII lowercase while preserving
    /// the exact decoded case of double-quoted names (matching PostgreSQL identifier semantics).
    pub(super) fn parse_savepoint_name(&mut self) -> Result<String> {
        match self.bump() {
            Some(Token::Ident(s)) => Ok(s.to_ascii_lowercase()),
            Some(Token::QuotedIdent(s)) => {
                if s.is_empty() {
                    Err(self.err("savepoint name cannot be empty"))
                } else {
                    Ok(s)
                }
            }
            other => Err(self.err(format!("expected savepoint name, found {other:?}"))),
        }
    }

    pub(super) fn parse_begin(&mut self, require_transaction: bool) -> Result<Statement> {
        if require_transaction {
            self.expect_kw("TRANSACTION")?;
        } else {
            let _ = self.eat_kw("WORK") || self.eat_kw("TRANSACTION");
        }
        let mut read_only = None;
        loop {
            let _ = self.consume_if(&Token::Comma);
            if self.eat_kw("READ") {
                if self.eat_kw("WRITE") {
                    read_only = Some(false);
                    continue;
                }
                if self.eat_kw("ONLY") {
                    read_only = Some(true);
                    continue;
                }
                return Err(self.err("expected ONLY or WRITE after READ"));
            }
            if self.eat_kw("NOT") {
                self.expect_kw("DEFERRABLE")?;
                continue;
            }
            if self.eat_kw("DEFERRABLE") {
                return Err(Error::Unsupported {
                    message: "DEFERRABLE transactions are not supported".to_owned(),
                });
            }
            if self.eat_kw("ISOLATION") {
                self.expect_kw("LEVEL")?;
                if self.eat_kw("REPEATABLE") && self.eat_kw("READ") {
                    continue;
                }
                return Err(Error::Unsupported {
                    message: "unsupported transaction isolation level (only REPEATABLE READ / Snapshot Isolation is supported)".to_owned(),
                });
            }
            break;
        }
        Ok(Statement::Begin { read_only })
    }

    pub(super) fn parse_insert(&mut self) -> Result<Statement> {
        self.expect_kw("INTO")?;
        let table = self.parse_table_name()?;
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
        let overriding = if self.eat_kw("OVERRIDING") {
            let kind = if self.eat_kw("SYSTEM") {
                OverridingKind::System
            } else if self.eat_kw("USER") {
                OverridingKind::User
            } else {
                return Err(self.err("expected SYSTEM or USER after OVERRIDING"));
            };
            self.expect_kw("VALUE")?;
            Some(kind)
        } else {
            None
        };
        let mut columns = columns;
        let source = if self.eat_kw("DEFAULT") {
            self.expect_kw("VALUES")?;
            if columns.is_some() {
                return Err(self.err("INSERT ... DEFAULT VALUES cannot specify a column list"));
            }
            columns = Some(Vec::new());
            InsertSource::Values(vec![Vec::new()])
        } else if self.eat_kw("VALUES") {
            let mut rows = Vec::new();
            loop {
                self.expect(&Token::LParen)?;
                let mut vals = Vec::new();
                loop {
                    Limit::Columns.check(vals.len() + 1, || "VALUES row".into())?;
                    vals.push(self.parse_insert_value()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                rows.push(vals);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            InsertSource::Values(rows)
        } else if self.is_kw("SELECT") || self.is_kw("WITH") {
            InsertSource::Select(Box::new(self.parse_select()?))
        } else {
            return Err(self.err(format!(
                "expected VALUES, DEFAULT VALUES, or SELECT in INSERT, found {:?}",
                self.peek()
            )));
        };
        let on_conflict = if self.eat_kw("ON") {
            Some(self.parse_on_conflict()?)
        } else {
            None
        };
        let returning = if self.eat_kw("RETURNING") {
            Some(self.parse_returning_list()?)
        } else {
            None
        };
        Ok(Statement::Insert {
            table,
            columns,
            overriding,
            source,
            on_conflict,
            returning,
        })
    }

    pub(super) fn parse_on_conflict(&mut self) -> Result<OnConflictClause> {
        self.expect_kw("CONFLICT")?;
        let target_columns = if self.consume_if(&Token::LParen) {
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
        self.expect_kw("DO")?;
        let action = if self.eat_kw("NOTHING") {
            ConflictAction::DoNothing
        } else if self.eat_kw("UPDATE") {
            if target_columns.is_none() {
                return Err(self.err("ON CONFLICT DO UPDATE requires inference specification"));
            }
            self.expect_kw("SET")?;
            let mut assignments = Vec::new();
            loop {
                self.bump_nodes(1)?;
                let col = self.parse_ident()?;
                self.expect(&Token::Eq)?;
                let val = self.parse_update_expr()?;
                assignments.push((col, val));
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            let filter = if self.eat_kw("WHERE") {
                Some(self.parse_expr()?)
            } else {
                None
            };
            ConflictAction::DoUpdate {
                assignments,
                filter,
            }
        } else {
            return Err(self.err(format!(
                "expected NOTHING or UPDATE after ON CONFLICT DO, found {:?}",
                self.peek()
            )));
        };
        Ok(OnConflictClause {
            target_columns,
            action,
        })
    }

    pub(super) fn parse_returning_list(&mut self) -> Result<Vec<SelectItem>> {
        let mut items = Vec::new();
        loop {
            Limit::Columns.check(items.len() + 1, || "RETURNING list".into())?;
            items.push(self.parse_select_item()?);
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        Ok(items)
    }

    pub(super) fn parse_insert_value(&mut self) -> Result<InsertValue> {
        if self.eat_kw("DEFAULT") {
            return Ok(InsertValue::Default);
        }
        // Flat scalar literals and parameters in `INSERT ... VALUES` carry no expression tree and
        // are already bounded by `Limit::Tokens`, `Limit::Columns`, and `QueryMemoryPool`
        // (ADR-0066), so parse them directly without charging `Limit::AstNodes`. Compound
        // expressions fall through to `parse_expr()` and remain fully bounded by `Limit::AstNodes`
        // and `Limit::ExprDepth`.
        let save = self.pos;
        if let Some(dec) = self.try_take_decimal_text()
            && matches!(self.peek(), Some(Token::Comma | Token::RParen))
        {
            return Ok(InsertValue::DecimalText(dec));
        }
        self.pos = save;
        if let Some(&Token::Param(idx)) = self.peek()
            && matches!(self.peek_next(), Some(Token::Comma | Token::RParen))
        {
            self.pos += 1;
            return Ok(InsertValue::Expr(SqlExpr::Param(idx)));
        }
        let flat_scalar = match self.peek() {
            Some(Token::Int(_) | Token::Float(_) | Token::Str(_)) => {
                matches!(self.peek_next(), Some(Token::Comma | Token::RParen))
            }
            Some(Token::Ident(s))
                if s.eq_ignore_ascii_case("NULL")
                    || s.eq_ignore_ascii_case("TRUE")
                    || s.eq_ignore_ascii_case("FALSE") =>
            {
                matches!(self.peek_next(), Some(Token::Comma | Token::RParen))
            }
            Some(Token::Minus)
                if matches!(self.peek_next(), Some(Token::Int(_) | Token::Float(_))) =>
            {
                matches!(
                    self.tokens.get(self.pos + 2),
                    Some(Token::Comma | Token::RParen)
                )
            }
            _ => false,
        };
        if flat_scalar {
            return Ok(InsertValue::Expr(SqlExpr::Literal(self.parse_literal()?)));
        }
        Ok(InsertValue::Expr(self.parse_expr()?))
    }

    pub(super) fn parse_update_with_ctes(
        &mut self,
        ctes: Vec<CteDef>,
        recursive: bool,
    ) -> Result<Statement> {
        let _ = self.eat_kw("ONLY");
        let table = self.parse_table_name()?;
        let alias = self.parse_optional_table_alias()?;
        self.expect_kw("SET")?;
        let mut assignments = Vec::new();
        loop {
            self.bump_nodes(1)?;
            if self.consume_if(&Token::LParen) {
                let mut columns = Vec::new();
                loop {
                    Limit::Columns.check(columns.len() + 1, || "UPDATE SET column list".into())?;
                    columns.push(self.parse_ident()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                self.expect(&Token::Eq)?;
                let explicit_row = self.eat_kw("ROW");
                self.expect(&Token::LParen)?;
                let is_direct_sub = !explicit_row
                    && (self.is_kw("SELECT") || self.is_kw("WITH") || self.is_kw("VALUES"));
                let mut parsed_sub: Option<Box<SelectStmt>> = None;
                if is_direct_sub {
                    let q = self.parse_select_boxed()?;
                    self.expect(&Token::RParen)?;
                    parsed_sub = Some(q);
                } else if !explicit_row && self.peek() == Some(&Token::LParen) {
                    let save_pos = self.pos;
                    let save_nodes = self.nodes;
                    let save_ctes = self.total_ctes;
                    if let Ok(q) = self.parse_select_boxed()
                        && self.consume_if(&Token::RParen)
                    {
                        parsed_sub = Some(q);
                    } else {
                        self.pos = save_pos;
                        self.nodes = save_nodes;
                        self.total_ctes = save_ctes;
                    }
                }
                if let Some(query) = parsed_sub {
                    assignments.push(SqlUpdateAssignment::MultiSubquery { columns, query });
                } else {
                    let mut values = Vec::new();
                    loop {
                        Limit::Columns
                            .check(values.len() + 1, || "UPDATE SET value list".into())?;
                        values.push(self.parse_update_expr()?);
                        if !self.consume_if(&Token::Comma) {
                            break;
                        }
                    }
                    self.expect(&Token::RParen)?;
                    assignments.push(SqlUpdateAssignment::MultiExpr { columns, values });
                }
            } else {
                let col = self.parse_ident()?;
                self.expect(&Token::Eq)?;
                let val = self.parse_update_expr()?;
                assignments.push(SqlUpdateAssignment::Single(col, val));
            }
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        let from = if self.eat_kw("FROM") {
            Some(self.parse_from_list()?)
        } else {
            None
        };
        let filter = if self.eat_kw("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = if self.eat_kw("RETURNING") {
            Some(self.parse_returning_list()?)
        } else {
            None
        };
        Ok(Statement::Update {
            ctes,
            recursive,
            table,
            alias,
            assignments,
            from,
            filter,
            returning,
        })
    }

    pub(super) fn parse_update_expr(&mut self) -> Result<SqlUpdateExpr> {
        self.bump_nodes(1)?;
        if self.eat_kw("DEFAULT") {
            return Ok(SqlUpdateExpr::Default);
        }
        let save = self.pos;
        if let Some(dec) = self.try_take_decimal_text()
            && (self.is_eof()
                || matches!(
                    self.peek(),
                    Some(Token::Comma | Token::RParen | Token::Semicolon)
                )
                || self.is_kw("FROM")
                || self.is_kw("WHERE")
                || self.is_kw("RETURNING"))
        {
            return Ok(SqlUpdateExpr::DecimalLiteral(dec));
        }
        self.pos = save;
        Ok(SqlUpdateExpr::Expr(self.parse_expr()?))
    }

    pub(super) fn parse_delete_with_ctes(
        &mut self,
        ctes: Vec<CteDef>,
        recursive: bool,
    ) -> Result<Statement> {
        self.expect_kw("FROM")?;
        let _ = self.eat_kw("ONLY");
        let table = self.parse_table_name()?;
        let alias = self.parse_optional_table_alias()?;
        let using = if self.eat_kw("USING") {
            Some(self.parse_from_list()?)
        } else {
            None
        };
        let filter = if self.eat_kw("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = if self.eat_kw("RETURNING") {
            Some(self.parse_returning_list()?)
        } else {
            None
        };
        Ok(Statement::Delete {
            ctes,
            recursive,
            table,
            alias,
            using,
            filter,
            returning,
        })
    }
}

pub(super) fn parse_agg_func_name(name: &str) -> Option<AggFunc> {
    if name.eq_ignore_ascii_case("COUNT") {
        Some(AggFunc::Count)
    } else if name.eq_ignore_ascii_case("SUM") {
        Some(AggFunc::Sum)
    } else if name.eq_ignore_ascii_case("AVG") {
        Some(AggFunc::Avg)
    } else if name.eq_ignore_ascii_case("MIN") {
        Some(AggFunc::Min)
    } else if name.eq_ignore_ascii_case("MAX") {
        Some(AggFunc::Max)
    } else if name.eq_ignore_ascii_case("BOOL_AND") || name.eq_ignore_ascii_case("EVERY") {
        Some(AggFunc::BoolAnd)
    } else if name.eq_ignore_ascii_case("BOOL_OR") {
        Some(AggFunc::BoolOr)
    } else if name.eq_ignore_ascii_case("ARRAY_AGG") {
        Some(AggFunc::ArrayAgg)
    } else if name.eq_ignore_ascii_case("STRING_AGG") {
        Some(AggFunc::StringAgg)
    } else if name.eq_ignore_ascii_case("JSONB_AGG") || name.eq_ignore_ascii_case("JSON_AGG") {
        Some(AggFunc::JsonbAgg)
    } else if name.eq_ignore_ascii_case("JSONB_OBJECT_AGG")
        || name.eq_ignore_ascii_case("JSON_OBJECT_AGG")
    {
        Some(AggFunc::JsonbObjectAgg)
    } else if name.eq_ignore_ascii_case("STDDEV") || name.eq_ignore_ascii_case("STDDEV_SAMP") {
        Some(AggFunc::StddevSamp)
    } else if name.eq_ignore_ascii_case("STDDEV_POP") {
        Some(AggFunc::StddevPop)
    } else if name.eq_ignore_ascii_case("VARIANCE") || name.eq_ignore_ascii_case("VAR_SAMP") {
        Some(AggFunc::VarSamp)
    } else if name.eq_ignore_ascii_case("VAR_POP") {
        Some(AggFunc::VarPop)
    } else if name.eq_ignore_ascii_case("PERCENTILE_CONT") {
        Some(AggFunc::PercentileCont)
    } else if name.eq_ignore_ascii_case("PERCENTILE_DISC") {
        Some(AggFunc::PercentileDisc)
    } else {
        None
    }
}

pub(super) fn fuse_json_step(mut lhs: SqlExpr, key: SqlExpr, is_text: bool) -> SqlExpr {
    if let SqlExpr::Literal(Value::Text(p2)) = &key
        && !p2.is_empty()
        && !p2.contains('.')
        && p2.as_ref() != "$"
    {
        let path_func = if is_text { "JSON_TEXT" } else { "JSON_EXTRACT" };
        if let SqlExpr::Func { name, args, .. } = &mut lhs
            && name == "JSON_EXTRACT"
            && args.len() == 2
            && let SqlExpr::Literal(Value::Text(p1)) = &args[1]
            && !p1.is_empty()
            && !p1.contains('.')
            && p1.as_ref() != "$"
        {
            let combined = format!("{p1}.{p2}");
            let target = args.remove(0);
            return SqlExpr::func(
                path_func,
                vec![target, SqlExpr::Literal(Value::text(&combined))],
            );
        }
        return SqlExpr::func(path_func, vec![lhs, key]);
    }
    let field_func = if is_text {
        "JSON_FIELD_TEXT"
    } else {
        "JSON_FIELD"
    };
    SqlExpr::func(field_func, vec![lhs, key])
}

pub(super) fn has_branch_modifiers(s: &SelectStmt) -> bool {
    !s.order_by.is_empty()
        || s.limit.is_some()
        || s.offset.is_some()
        || s.limit_expr.is_some()
        || s.offset_expr.is_some()
        || !s.ctes.is_empty()
        || !s.locking.is_empty()
}

pub(super) fn wrap_as_derived_placeholder() -> SelectStmt {
    SelectStmt {
        ctes: Vec::new(),
        recursive: false,
        distinct: false,
        items: Vec::new(),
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
        unions: Vec::new(),
        locking: Vec::new(),
    }
}

pub(super) fn wrap_as_derived(stmt: SelectStmt) -> SelectStmt {
    SelectStmt {
        ctes: Vec::new(),
        recursive: false,
        distinct: false,
        items: vec![SelectItem::Wildcard(None)],
        from: Some(TableRef {
            name: "__set_branch".to_owned(),
            alias: Some("__set_branch".to_owned()),
            subquery: Some(Box::new(stmt)),
            table_func: None,
            with_ordinality: false,
            column_aliases: Vec::new(),
            name_span: None,
        }),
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
        unions: Vec::new(),
        locking: Vec::new(),
    }
}

/// Core keywords disallowed as both bare table aliases and bare column aliases (`ADR-0099`).
const RESERVED_ALIAS_COMMON: &[&str] = &[
    "ALL",
    "ANALYSE",
    "ANALYZE",
    "AND",
    "ANY",
    "ARRAY",
    "AS",
    "ASC",
    "ASYMMETRIC",
    "BETWEEN",
    "BOTH",
    "CASE",
    "CAST",
    "CHECK",
    "COLLATE",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "DEFAULT",
    "DEFERRABLE",
    "DESC",
    "DISTINCT",
    "DO",
    "ELSE",
    "END",
    "EXCEPT",
    "EXISTS",
    "FALSE",
    "FETCH",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "GRANT",
    "GROUP",
    "HAVING",
    "ILIKE",
    "IN",
    "INITIALLY",
    "INNER",
    "INTERSECT",
    "INTO",
    "IS",
    "ISNULL",
    "JOIN",
    "LATERAL",
    "LEADING",
    "LEFT",
    "LIKE",
    "LIMIT",
    "NATURAL",
    "NOT",
    "NOTNULL",
    "NULL",
    "OFFSET",
    "ON",
    "ONLY",
    "OPERATOR",
    "OR",
    "ORDER",
    "OUTER",
    "OVER",
    "PLACING",
    "PRIMARY",
    "REFERENCES",
    "RETURNING",
    "RIGHT",
    "SELECT",
    "SEMI",
    "SET",
    "SOME",
    "SYMMETRIC",
    "TABLE",
    "THEN",
    "TO",
    "TRAILING",
    "TRUE",
    "UNION",
    "UNIQUE",
    "USING",
    "VALUES",
    "VARIADIC",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
];

/// Additional keywords disallowed only as bare table aliases.
const RESERVED_TABLE_ALIAS_EXTRA: &[&str] = &[
    "ANTI",
    "CONFLICT",
    "DELETE",
    "DROP",
    "INSERT",
    "TABLESAMPLE",
    "UPDATE",
];

/// Additional keywords disallowed only as bare column aliases.
const RESERVED_COLUMN_ALIAS_EXTRA: &[&str] = &["FILTER", "PRECISION", "WITHIN"];

/// Keywords that cannot be used as bare (unquoted, `AS`-less) table aliases (PG / `sqlparser-rs`,
/// `ADR-0099`): prevents clause starters like `FOR` (`SELECT * FROM t FOR UPDATE`), `USING`
/// (`JOIN (...) USING (id)`), `FETCH`, `INTO`, `LATERAL`, `TABLESAMPLE`, `ISNULL`/`NOTNULL`, and
/// core reserved keywords from being swallowed as table aliases.
pub(crate) fn is_reserved_table_alias(s: &str) -> bool {
    RESERVED_ALIAS_COMMON
        .iter()
        .chain(RESERVED_TABLE_ALIAS_EXTRA.iter())
        .any(|kw| s.eq_ignore_ascii_case(kw))
}

/// Keywords that cannot be used as bare (unquoted, `AS`-less) column aliases (PG `AS_LABEL`,
/// `ADR-0099`): permits common unquoted labels like `SELECT 1 key`, `SELECT 1 value`, `SELECT 1
/// count`, while rejecting clause starters and operators (`FROM`, `WHERE`, `FOR`, `FETCH`,
/// `ISNULL`, `NOTNULL`, `UNION`, `RETURNING`, `USING`, etc.).
pub(super) fn is_reserved_column_alias(s: &str) -> bool {
    RESERVED_ALIAS_COMMON
        .iter()
        .chain(RESERVED_COLUMN_ALIAS_EXTRA.iter())
        .any(|kw| s.eq_ignore_ascii_case(kw))
}
