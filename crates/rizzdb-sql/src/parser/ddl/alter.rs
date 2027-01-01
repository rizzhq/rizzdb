//! `ALTER TABLE` and `ALTER SEQUENCE` parsing.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use super::super::*;

impl<'a> Parser<'a> {
    pub(in crate::parser) fn parse_alter(&mut self) -> Result<Statement> {
        if self.eat_kw("TYPE") {
            return self.parse_alter_type();
        }
        if self.eat_kw("SEQUENCE") {
            let if_exists = if self.eat_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let name = self.parse_object_name()?;
            let options = self.parse_sequence_options(true)?;
            return Ok(Statement::Utility(Utility::AlterSequence(AlterSequence {
                name,
                if_exists,
                options,
            })));
        }
        self.expect_kw("TABLE")?;
        let if_exists = if self.eat_kw("IF") {
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        let _ = self.eat_kw("ONLY");
        let table = self.parse_object_name()?;
        // PostgreSQL `RENAME` forms are single-action statements (not comma-chained).
        if self.eat_kw("RENAME") {
            let op = if self.eat_kw("COLUMN") {
                let old_name = self.parse_ident()?;
                self.expect_kw("TO")?;
                let new_name = self.parse_ident()?;
                AlterTableOp::RenameColumn { old_name, new_name }
            } else if self.eat_kw("CONSTRAINT") {
                let old_name = self.parse_ident()?;
                self.expect_kw("TO")?;
                let new_name = self.parse_ident()?;
                AlterTableOp::RenameConstraint { old_name, new_name }
            } else if self.eat_kw("TO") {
                let new_name = self.parse_ident()?;
                AlterTableOp::RenameTable { new_name }
            } else {
                let old_name = self.parse_ident()?;
                self.expect_kw("TO")?;
                let new_name = self.parse_ident()?;
                AlterTableOp::RenameColumn { old_name, new_name }
            };
            return Ok(Statement::Utility(Utility::AlterTable {
                table,
                if_exists,
                ops: vec![op],
            }));
        }
        let mut ops = Vec::new();
        loop {
            self.bump_nodes(1)?;
            Limit::TableConstraints.check(ops.len() + 1, || "ALTER TABLE".into())?;
            ops.push(self.parse_alter_table_action(&table.name)?);
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        Ok(Statement::Utility(Utility::AlterTable {
            table,
            if_exists,
            ops,
        }))
    }

    fn parse_alter_table_action(&mut self, table: &str) -> Result<AlterTableOp> {
        if self.eat_kw("ADD") {
            if self.eat_kw("COLUMN") {
                return self.parse_alter_add_column();
            }
            if self.eat_kw("CONSTRAINT") {
                let name = Some(self.parse_ident()?);
                return self.parse_alter_add_constraint(name);
            }
            if (self.is_kw("PRIMARY") && self.peek_next_is_kw("KEY"))
                || (self.is_kw("FOREIGN") && self.peek_next_is_kw("KEY"))
                || (self.is_kw("UNIQUE") && self.peek_next() == Some(&Token::LParen))
                || (self.is_kw("CHECK") && self.peek_next() == Some(&Token::LParen))
            {
                return self.parse_alter_add_constraint(None);
            }
            return self.parse_alter_add_column();
        }
        if self.eat_kw("DROP") {
            if self.eat_kw("COLUMN") {
                return self.parse_alter_drop_column();
            }
            if self.eat_kw("CONSTRAINT") {
                let if_exists = if self.eat_kw("IF") {
                    self.expect_kw("EXISTS")?;
                    true
                } else {
                    false
                };
                let name = self.parse_ident()?;
                let cascade = if self.eat_kw("CASCADE") {
                    true
                } else {
                    let _ = self.eat_kw("RESTRICT");
                    false
                };
                return Ok(AlterTableOp::DropConstraint {
                    if_exists,
                    name,
                    cascade,
                });
            }
            return self.parse_alter_drop_column();
        }
        if self.eat_kw("ALTER") {
            let _ = self.eat_kw("COLUMN");
            let name = self.parse_ident()?;
            if self.eat_kw("SET") {
                if self.eat_kw("NOT") {
                    self.expect_kw("NULL")?;
                    return Ok(AlterTableOp::AlterColumnSetNotNull { name });
                }
                if self.eat_kw("DEFAULT") {
                    let start = self.pos;
                    let _ = self.parse_expr()?;
                    let end = self.pos;
                    return Ok(AlterTableOp::AlterColumnSetDefault {
                        name,
                        expr: self.slice_tokens(start, end),
                    });
                }
                if self.eat_kw("DATA") {
                    self.expect_kw("TYPE")?;
                    return self.parse_alter_column_type(name);
                }
                return Err(self.err(format!(
                    "expected NOT NULL, DEFAULT, or DATA TYPE after ALTER COLUMN {name:?} SET, found {:?}",
                    self.peek()
                )));
            }
            if self.eat_kw("DROP") {
                if self.eat_kw("NOT") {
                    self.expect_kw("NULL")?;
                    return Ok(AlterTableOp::AlterColumnDropNotNull { name });
                }
                if self.eat_kw("DEFAULT") {
                    return Ok(AlterTableOp::AlterColumnDropDefault { name });
                }
                return Err(self.err(format!(
                    "expected NOT NULL or DEFAULT after ALTER COLUMN {name:?} DROP, found {:?}",
                    self.peek()
                )));
            }
            if self.eat_kw("TYPE") {
                return self.parse_alter_column_type(name);
            }
            return Err(self.err(format!(
                "expected SET, DROP, or TYPE after ALTER COLUMN {name:?}, found {:?}",
                self.peek()
            )));
        }
        if self.eat_kw("VALIDATE") {
            self.expect_kw("CONSTRAINT")?;
            let name = self.parse_ident()?;
            return Ok(AlterTableOp::ValidateConstraint { name });
        }
        Err(self.err(format!(
            "expected ADD, DROP, ALTER, RENAME, or VALIDATE after ALTER TABLE {table:?}, found {:?}",
            self.peek()
        )))
    }

    fn parse_alter_drop_column(&mut self) -> Result<AlterTableOp> {
        let if_exists = if self.eat_kw("IF") {
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        let name = self.parse_ident()?;
        let cascade = if self.eat_kw("CASCADE") {
            true
        } else {
            let _ = self.eat_kw("RESTRICT");
            false
        };
        Ok(AlterTableOp::DropColumn {
            if_exists,
            name,
            cascade,
        })
    }

    fn parse_alter_column_type(&mut self, name: String) -> Result<AlterTableOp> {
        let (data_type, type_bound) = self.parse_column_sql_type_with_bound()?;
        let using_expr = if self.eat_kw("USING") {
            let start = self.pos;
            let _ = self.parse_expr()?;
            let end = self.pos;
            Some(self.slice_tokens(start, end))
        } else {
            None
        };
        Ok(AlterTableOp::AlterColumnType {
            name,
            data_type,
            type_bound,
            using_expr,
        })
    }

    fn parse_optional_not_valid(&mut self) -> Result<bool> {
        if self.eat_kw("NOT") {
            self.expect_kw("VALID")?;
            Ok(false)
        } else {
            Ok(true)
        }
    }

    fn parse_alter_add_constraint(&mut self, name: Option<String>) -> Result<AlterTableOp> {
        if self.eat_kw("PRIMARY") {
            self.expect_kw("KEY")?;
            self.expect(&Token::LParen)?;
            let mut columns = Vec::new();
            loop {
                self.bump_nodes(1)?;
                Limit::Columns.check(columns.len() + 1, || "PRIMARY KEY".into())?;
                columns.push(self.parse_ident()?);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            return Ok(AlterTableOp::AddPrimaryKey { name, columns });
        }
        if self.eat_kw("UNIQUE") {
            self.expect(&Token::LParen)?;
            let mut columns = Vec::new();
            loop {
                self.bump_nodes(1)?;
                Limit::Columns.check(columns.len() + 1, || "UNIQUE constraint".into())?;
                columns.push(self.parse_ident()?);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            return Ok(AlterTableOp::AddUnique { name, columns });
        }
        if self.eat_kw("CHECK") {
            self.expect(&Token::LParen)?;
            let start = self.pos;
            let _ = self.parse_expr()?;
            let end = self.pos;
            self.expect(&Token::RParen)?;
            let validated = self.parse_optional_not_valid()?;
            return Ok(AlterTableOp::AddCheck {
                check: ParsedCheckConstraint {
                    name,
                    expr_sql: self.slice_tokens(start, end),
                    validated,
                },
            });
        }
        if self.eat_kw("FOREIGN") {
            self.expect_kw("KEY")?;
            self.expect(&Token::LParen)?;
            let mut columns = Vec::new();
            loop {
                self.bump_nodes(1)?;
                Limit::Columns.check(columns.len() + 1, || "FOREIGN KEY".into())?;
                columns.push(self.parse_ident()?);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            self.expect_kw("REFERENCES")?;
            let fk = self.parse_references_clause(name, columns)?;
            let validated = self.parse_optional_not_valid()?;
            return Ok(AlterTableOp::AddForeignKey { fk, validated });
        }
        Err(self.err(format!(
            "expected PRIMARY KEY, UNIQUE, FOREIGN KEY, or CHECK after ADD CONSTRAINT, found {:?}",
            self.peek()
        )))
    }

    fn parse_alter_add_column(&mut self) -> Result<AlterTableOp> {
        let if_not_exists = if self.eat_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        let col_name = self.parse_ident()?;
        let is_serial = matches!(
            self.peek(),
            Some(Token::Ident(s))
                if s.eq_ignore_ascii_case("SERIAL")
                    || s.eq_ignore_ascii_case("BIGSERIAL")
                    || s.eq_ignore_ascii_case("SMALLSERIAL")
        );
        let (data_type, type_bound) = self.parse_column_sql_type_with_bound()?;
        let mut nullable = !is_serial;
        let mut default_expr: Option<String> = None;
        let mut auto_sequence = if is_serial {
            Some(AutoSequenceCol {
                column: col_name.clone(),
                data_type: data_type.as_builtin().expect("SERIAL is built-in"),
                identity: None,
                options: SequenceOptions::default(),
            })
        } else {
            None
        };
        let mut inline_primary_key = false;
        let mut inline_uniques = Vec::new();
        let mut inline_checks = Vec::new();
        let mut inline_foreign_keys = Vec::new();
        loop {
            self.bump_nodes(1)?;
            let col_constraint_name = if self.eat_kw("CONSTRAINT") {
                Some(self.parse_ident()?)
            } else {
                None
            };
            if self.eat_kw("NOT") {
                self.expect_kw("NULL")?;
                nullable = false;
            } else if self.eat_kw("NULL") {
                nullable = true;
            } else if self.eat_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                nullable = false;
                inline_primary_key = true;
            } else if self.eat_kw("UNIQUE") {
                inline_uniques.push(col_constraint_name);
            } else if self.eat_kw("REFERENCES") {
                inline_foreign_keys.push(
                    self.parse_references_clause(col_constraint_name, vec![col_name.clone()])?,
                );
            } else if self.eat_kw("GENERATED") {
                if default_expr.is_some() || auto_sequence.is_some() {
                    return Err(self.err(format!(
                        "column {col_name:?} cannot combine DEFAULT/SERIAL with GENERATED AS IDENTITY"
                    )));
                }
                let kind = if self.eat_kw("ALWAYS") {
                    rizzdb_core::IdentityKind::Always
                } else if self.eat_kw("BY") {
                    self.expect_kw("DEFAULT")?;
                    rizzdb_core::IdentityKind::ByDefault
                } else {
                    return Err(self.err("expected ALWAYS or BY DEFAULT after GENERATED"));
                };
                self.expect_kw("AS")?;
                self.expect_kw("IDENTITY")?;
                let mut seq_opts = SequenceOptions::default();
                if self.consume_if(&Token::LParen) {
                    seq_opts = self.parse_sequence_options(false)?;
                    self.expect(&Token::RParen)?;
                }
                let id_dt = data_type.as_builtin().ok_or_else(|| {
                    self.err("identity column type must be smallint, integer, or bigint")
                })?;
                nullable = false;
                auto_sequence = Some(AutoSequenceCol {
                    column: col_name.clone(),
                    data_type: id_dt,
                    identity: Some(kind),
                    options: seq_opts,
                });
            } else if self.eat_kw("DEFAULT") {
                if default_expr.is_some() || auto_sequence.is_some() {
                    return Err(self.err(format!(
                        "column {col_name:?} has multiple DEFAULT/IDENTITY clauses"
                    )));
                }
                let start = self.pos;
                let _ = self.parse_expr()?;
                let end = self.pos;
                default_expr = Some(self.slice_tokens(start, end));
            } else if self.eat_kw("CHECK") {
                self.expect(&Token::LParen)?;
                let start = self.pos;
                let _ = self.parse_expr()?;
                let end = self.pos;
                self.expect(&Token::RParen)?;
                inline_checks.push(ParsedCheckConstraint::new(
                    col_constraint_name,
                    self.slice_tokens(start, end),
                ));
            } else if col_constraint_name.is_some() {
                return Err(self.err(format!(
                    "expected column constraint after CONSTRAINT, found {:?}",
                    self.peek()
                )));
            } else {
                break;
            }
        }
        Ok(AlterTableOp::AddColumn(Box::new(AlterAddColumn {
            if_not_exists,
            column: ParsedColumnDef {
                name: col_name,
                data_type,
                nullable,
            },
            default_expr,
            type_bound,
            auto_sequence,
            inline_primary_key,
            inline_uniques,
            inline_checks,
            inline_foreign_keys,
        })))
    }
}
