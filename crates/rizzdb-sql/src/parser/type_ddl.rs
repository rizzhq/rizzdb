//! `CREATE TYPE`, `ALTER TYPE`, `DROP TYPE`, and user-defined SQL type-name parsing (`docs/internals/sql-and-types.md`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use super::*;
use crate::utility::{AlterTypeOp, SqlTypeName};

impl<'a> Parser<'a> {
    /// Parses `TYPE [schema.]name AS ENUM (['label', ...])` after `CREATE` has been consumed.
    pub(super) fn parse_create_type(&mut self) -> Result<Statement> {
        let name = self.parse_object_name()?;
        self.expect_kw("AS")?;
        if !self.eat_kw("ENUM") {
            return Err(Error::Unsupported {
                message: "only CREATE TYPE ... AS ENUM (...) is supported".to_owned(),
            });
        }
        self.expect(&Token::LParen)?;
        let mut labels = Vec::new();
        if self.peek() != Some(&Token::RParen) {
            loop {
                labels.push(self.parse_string_literal()?);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
        }
        self.expect(&Token::RParen)?;
        Ok(Statement::Utility(Utility::CreateTypeEnum { name, labels }))
    }

    /// Parses `TYPE [schema.]name {ADD VALUE ... | RENAME VALUE ... | RENAME TO ...}` after
    /// `ALTER` has been consumed.
    pub(super) fn parse_alter_type(&mut self) -> Result<Statement> {
        let name = self.parse_object_name()?;
        let op = if self.eat_kw("ADD") {
            self.expect_kw("VALUE")?;
            let if_not_exists = if self.eat_kw("IF") {
                self.expect_kw("NOT")?;
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let label = self.parse_string_literal()?;
            let placement = if self.eat_kw("BEFORE") {
                rizzdb_core::EnumPlacement::Before(self.parse_string_literal()?)
            } else if self.eat_kw("AFTER") {
                rizzdb_core::EnumPlacement::After(self.parse_string_literal()?)
            } else {
                rizzdb_core::EnumPlacement::End
            };
            AlterTypeOp::AddValue {
                label,
                if_not_exists,
                placement,
            }
        } else if self.eat_kw("RENAME") {
            if self.eat_kw("VALUE") {
                let old_label = self.parse_string_literal()?;
                self.expect_kw("TO")?;
                let new_label = self.parse_string_literal()?;
                AlterTypeOp::RenameValue {
                    old_label,
                    new_label,
                }
            } else {
                self.expect_kw("TO")?;
                let new_name = self.parse_ident()?;
                AlterTypeOp::RenameTo { new_name }
            }
        } else {
            return Err(self.err(format!(
                "expected ADD VALUE or RENAME after ALTER TYPE, found {:?}",
                self.peek()
            )));
        };
        Ok(Statement::Utility(Utility::AlterType { name, op }))
    }

    /// Parses `TYPE [IF EXISTS] [schema.]name [, ...] [CASCADE | RESTRICT]` after `DROP` has been
    /// consumed.
    pub(super) fn parse_drop_type(&mut self) -> Result<Statement> {
        let if_exists = if self.eat_kw("IF") {
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        let mut names = Vec::new();
        loop {
            names.push(self.parse_object_name()?);
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        let cascade = if self.eat_kw("CASCADE") {
            true
        } else {
            let _ = self.eat_kw("RESTRICT");
            false
        };
        Ok(Statement::Utility(Utility::DropType {
            names,
            if_exists,
            cascade,
        }))
    }

    fn parse_string_literal(&mut self) -> Result<String> {
        match self.bump() {
            Some(Token::Str(s)) => Ok(s),
            other => Err(self.err(format!("expected string literal, found {other:?}"))),
        }
    }

    /// Parses a column type spelling (built-in or user-defined, with optional `[]` / `ARRAY`
    /// suffixes) plus any built-in length/precision bound.
    pub(super) fn parse_column_sql_type_with_bound(
        &mut self,
    ) -> Result<(SqlTypeName, Option<ColumnTypeBound>)> {
        let (base, bound) = self.parse_sql_type_base_with_bound()?;
        let mut array_dims = 0usize;
        loop {
            if self.consume_if(&Token::LBracket) {
                if matches!(self.peek(), Some(Token::Int(_))) {
                    self.pos += 1;
                }
                self.expect(&Token::RBracket)?;
                array_dims += 1;
            } else if self.eat_kw("ARRAY") {
                if self.consume_if(&Token::LBracket) {
                    if matches!(self.peek(), Some(Token::Int(_))) {
                        self.pos += 1;
                    }
                    self.expect(&Token::RBracket)?;
                }
                array_dims += 1;
            } else {
                break;
            }
            if array_dims > rizzdb_core::array::MAX_ARRAY_DIMS {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "array dimensions exceed maximum (6)".to_owned(),
                });
            }
        }
        if array_dims > 0 {
            match base {
                SqlTypeName::Builtin(dt) => {
                    let arr_dt = DataType::array_of(dt)
                        .ok_or_else(|| self.err(format!("cannot create array of type {dt:?}")))?;
                    Ok((SqlTypeName::Builtin(arr_dt), None))
                }
                SqlTypeName::UserDefined { name, .. } => Ok((
                    SqlTypeName::UserDefined {
                        name,
                        is_array: true,
                    },
                    None,
                )),
            }
        } else {
            Ok((base, bound))
        }
    }

    /// Parses a base SQL type name (built-in or user-defined `[schema.]name`) without trailing
    /// array brackets, returning `(SqlTypeName, Option<ColumnTypeBound>)`.
    pub(super) fn parse_sql_type_base_with_bound(
        &mut self,
    ) -> Result<(SqlTypeName, Option<ColumnTypeBound>)> {
        let qualified_pg_catalog =
            self.is_kw("PG_CATALOG") && self.peek_next() == Some(&Token::Dot);
        if qualified_pg_catalog {
            let save = self.pos;
            self.pos += 2;
            if let Some((dt, bound)) = self.try_parse_builtin_data_type_with_bound()? {
                return Ok((SqlTypeName::Builtin(dt), bound));
            }
            self.pos = save;
            let schema = self.parse_ident()?;
            self.expect(&Token::Dot)?;
            let local = self.parse_ident()?;
            return Ok((
                SqlTypeName::UserDefined {
                    name: rizzdb_core::ParsedObjectName::qualified(schema, local),
                    is_array: false,
                },
                None,
            ));
        }
        // Non-pg_catalog `schema.type` is always a user-defined type reference.
        if self.peek_next() == Some(&Token::Dot) {
            let schema = self.parse_ident()?;
            self.expect(&Token::Dot)?;
            let local = self.parse_ident()?;
            return Ok((
                SqlTypeName::UserDefined {
                    name: rizzdb_core::ParsedObjectName::qualified(schema, local),
                    is_array: false,
                },
                None,
            ));
        }
        let save = self.pos;
        if let Some((dt, bound)) = self.try_parse_builtin_data_type_with_bound()? {
            return Ok((SqlTypeName::Builtin(dt), bound));
        }
        self.pos = save;
        let name = self.parse_ident()?;
        Ok((
            SqlTypeName::UserDefined {
                name: rizzdb_core::ParsedObjectName::unqualified(name),
                is_array: false,
            },
            None,
        ))
    }
}
