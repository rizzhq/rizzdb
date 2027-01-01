//! `CREATE TABLE`, `CREATE TABLE AS`, and foreign-key clause parsing.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use super::super::*;

impl<'a> Parser<'a> {
    pub(super) fn parse_create_table(&mut self) -> Result<Statement> {
        let if_not_exists = if self.eat_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        let name = self.parse_object_name()?;
        let is_ctas_col_list = self.peek() == Some(&Token::LParen)
            && matches!(
                self.pos.checked_add(1).and_then(|i| self.tokens.get(i)),
                Some(Token::Ident(_) | Token::QuotedIdent(_))
            )
            && matches!(
                self.pos.checked_add(2).and_then(|i| self.tokens.get(i)),
                Some(Token::Comma | Token::RParen)
            );
        if is_ctas_col_list || self.is_kw("AS") || self.is_kw("WITH") {
            let mut ctas_cols = Vec::new();
            if is_ctas_col_list {
                self.expect(&Token::LParen)?;
                loop {
                    self.bump_nodes(1)?;
                    Limit::Columns.check(ctas_cols.len() + 1, || "CREATE TABLE AS".into())?;
                    ctas_cols.push(self.parse_ident()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
            }
            let storage = self.parse_table_with_options()?;
            self.expect_kw("AS")?;
            let query_start = self.pos;
            let _query = self.parse_select()?;
            let query_end = self.pos;
            let query_sql = self.slice_tokens(query_start, query_end);
            let with_data = if self.eat_kw("WITH") {
                if self.eat_kw("NO") {
                    self.expect_kw("DATA")?;
                    false
                } else {
                    self.expect_kw("DATA")?;
                    true
                }
            } else {
                true
            };
            return Ok(Statement::Utility(Utility::CreateTableAs(CreateTableAs {
                name,
                if_not_exists,
                columns: ctas_cols,
                storage,
                query_sql,
                with_data,
            })));
        }
        self.expect(&Token::LParen)?;
        let mut columns: Vec<ParsedColumnDef> = Vec::new();
        let mut primary_key = Vec::new();
        let mut primary_key_name = None;
        let mut pk_clauses = 0usize;
        let mut default_exprs: Vec<(String, String)> = Vec::new();
        let mut checks: Vec<ParsedCheckConstraint> = Vec::new();
        let mut unique_constraints: Vec<(Option<String>, Vec<String>)> = Vec::new();
        let mut foreign_keys: Vec<ParsedForeignKey> = Vec::new();
        let mut type_bounds: Vec<(String, ColumnTypeBound)> = Vec::new();
        let mut auto_sequences: Vec<AutoSequenceCol> = Vec::new();
        let mut seen_cols: rizzdb_core::FxSet<String> = rizzdb_core::FxSet::new();
        let mut constraint_count = 0usize;
        loop {
            self.bump_nodes(1)?;
            let constraint_name = if self.eat_kw("CONSTRAINT") {
                Some(self.parse_ident()?)
            } else {
                None
            };
            if self.eat_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                pk_clauses += 1;
                if pk_clauses > 1 {
                    return Err(
                        self.err("CREATE TABLE cannot have more than one PRIMARY KEY constraint")
                    );
                }
                primary_key_name = constraint_name;
                self.expect(&Token::LParen)?;
                loop {
                    self.bump_nodes(1)?;
                    Limit::Columns.check(primary_key.len() + 1, || "PRIMARY KEY".into())?;
                    primary_key.push(self.parse_ident()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
            } else if self.eat_kw("UNIQUE") {
                constraint_count += 1;
                Limit::TableConstraints.check(constraint_count, || "CREATE TABLE".into())?;
                self.expect(&Token::LParen)?;
                let mut cols = Vec::new();
                loop {
                    self.bump_nodes(1)?;
                    Limit::Columns.check(cols.len() + 1, || "UNIQUE constraint".into())?;
                    cols.push(self.parse_ident()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                unique_constraints.push((constraint_name, cols));
            } else if self.eat_kw("FOREIGN") {
                constraint_count += 1;
                Limit::TableConstraints.check(constraint_count, || "CREATE TABLE".into())?;
                self.expect_kw("KEY")?;
                self.expect(&Token::LParen)?;
                let mut cols = Vec::new();
                loop {
                    self.bump_nodes(1)?;
                    Limit::Columns.check(cols.len() + 1, || "FOREIGN KEY".into())?;
                    cols.push(self.parse_ident()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                self.expect_kw("REFERENCES")?;
                foreign_keys.push(self.parse_references_clause(constraint_name, cols)?);
            } else if self.eat_kw("CHECK") {
                constraint_count += 1;
                Limit::TableConstraints.check(constraint_count, || "CREATE TABLE".into())?;
                self.expect(&Token::LParen)?;
                let start = self.pos;
                let _ = self.parse_expr()?;
                let end = self.pos;
                self.expect(&Token::RParen)?;
                checks.push(ParsedCheckConstraint::new(
                    constraint_name,
                    self.slice_tokens(start, end),
                ));
            } else if constraint_name.is_some() {
                return Err(self.err(format!(
                    "expected PRIMARY KEY, UNIQUE, FOREIGN KEY, or CHECK after CONSTRAINT, found {:?}",
                    self.peek()
                )));
            } else {
                Limit::Columns.check(columns.len() + 1, || "CREATE TABLE".into())?;
                let col_name = self.parse_ident()?;
                if !seen_cols.insert(col_name.clone()) {
                    return Err(self.err_kind(
                        rizzdb_core::QueryErrorKind::DuplicateColumn,
                        format!("duplicate column name {col_name:?}"),
                    ));
                }
                let is_serial = matches!(
                    self.peek(),
                    Some(Token::Ident(s))
                        if s.eq_ignore_ascii_case("SERIAL")
                            || s.eq_ignore_ascii_case("BIGSERIAL")
                            || s.eq_ignore_ascii_case("SMALLSERIAL")
                );
                let (data_type, bound) = self.parse_column_sql_type_with_bound()?;
                if let Some(b) = bound {
                    type_bounds.push((col_name.clone(), b));
                }
                let mut nullable = !is_serial;
                let mut has_default = false;
                let mut has_identity = false;
                if is_serial {
                    let serial_dt = data_type.as_builtin().expect("SERIAL is built-in");
                    auto_sequences.push(AutoSequenceCol {
                        column: col_name.clone(),
                        data_type: serial_dt,
                        identity: None,
                        options: SequenceOptions::default(),
                    });
                }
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
                        pk_clauses += 1;
                        if pk_clauses > 1 {
                            return Err(self.err(
                                "CREATE TABLE cannot have more than one PRIMARY KEY constraint",
                            ));
                        }
                        primary_key_name = col_constraint_name;
                        nullable = false;
                        primary_key.push(col_name.clone());
                    } else if self.eat_kw("UNIQUE") {
                        constraint_count += 1;
                        Limit::TableConstraints
                            .check(constraint_count, || "CREATE TABLE".into())?;
                        unique_constraints.push((col_constraint_name, vec![col_name.clone()]));
                    } else if self.eat_kw("REFERENCES") {
                        constraint_count += 1;
                        Limit::TableConstraints
                            .check(constraint_count, || "CREATE TABLE".into())?;
                        foreign_keys.push(self.parse_references_clause(
                            col_constraint_name,
                            vec![col_name.clone()],
                        )?);
                    } else if self.eat_kw("GENERATED") {
                        if has_default || has_identity || is_serial {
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
                        has_identity = true;
                        auto_sequences.push(AutoSequenceCol {
                            column: col_name.clone(),
                            data_type: id_dt,
                            identity: Some(kind),
                            options: seq_opts,
                        });
                    } else if self.eat_kw("DEFAULT") {
                        if has_default || has_identity {
                            return Err(self.err(format!(
                                "column {col_name:?} has multiple DEFAULT/IDENTITY clauses"
                            )));
                        }
                        let start = self.pos;
                        let _ = self.parse_expr()?;
                        let end = self.pos;
                        default_exprs.push((col_name.clone(), self.slice_tokens(start, end)));
                        has_default = true;
                    } else if self.eat_kw("CHECK") {
                        constraint_count += 1;
                        Limit::TableConstraints
                            .check(constraint_count, || "CREATE TABLE".into())?;
                        self.expect(&Token::LParen)?;
                        let start = self.pos;
                        let _ = self.parse_expr()?;
                        let end = self.pos;
                        self.expect(&Token::RParen)?;
                        checks.push(ParsedCheckConstraint::new(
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
                columns.push(ParsedColumnDef {
                    name: col_name,
                    data_type,
                    nullable,
                });
            }
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        for pk_col in &primary_key {
            if let Some(col) = columns.iter_mut().find(|c| c.name == *pk_col) {
                col.nullable = false;
            }
        }
        let storage = self.parse_table_with_options()?;
        Ok(Statement::Utility(Utility::CreateTable(CreateTable {
            name,
            if_not_exists,
            columns,
            primary_key,
            primary_key_name,
            storage,
            default_exprs,
            checks,
            unique_constraints,
            foreign_keys,
            type_bounds,
            auto_sequences,
        })))
    }

    pub(in crate::parser) fn parse_references_clause(
        &mut self,
        name: Option<String>,
        columns: Vec<String>,
    ) -> Result<ParsedForeignKey> {
        let parent_table = self.parse_object_name()?;
        let parent_columns = if self.consume_if(&Token::LParen) {
            let mut pcols = Vec::new();
            loop {
                pcols.push(self.parse_ident()?);
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            Some(pcols)
        } else {
            None
        };
        if self.eat_kw("MATCH") && !self.eat_kw("SIMPLE") {
            return Err(Error::Unsupported {
                message: "only MATCH SIMPLE is supported for FOREIGN KEY constraints".to_owned(),
            });
        }
        let mut on_delete: Option<ForeignKeyAction> = None;
        let mut on_update: Option<ForeignKeyAction> = None;
        while self.eat_kw("ON") {
            if self.eat_kw("DELETE") {
                if on_delete.is_some() {
                    return Err(self.err("multiple ON DELETE clauses specified for FOREIGN KEY"));
                }
                on_delete = Some(self.parse_fk_action()?);
            } else if self.eat_kw("UPDATE") {
                if on_update.is_some() {
                    return Err(self.err("multiple ON UPDATE clauses specified for FOREIGN KEY"));
                }
                on_update = Some(self.parse_fk_action()?);
            } else {
                return Err(self.err(format!(
                    "expected DELETE or UPDATE after ON in FOREIGN KEY, found {:?}",
                    self.peek()
                )));
            }
        }
        Ok(ParsedForeignKey {
            name,
            columns,
            parent_table,
            parent_columns,
            on_delete: on_delete.unwrap_or(ForeignKeyAction::NoAction),
            on_update: on_update.unwrap_or(ForeignKeyAction::NoAction),
        })
    }

    pub(in crate::parser) fn parse_fk_action(&mut self) -> Result<ForeignKeyAction> {
        if self.eat_kw("RESTRICT") {
            Ok(ForeignKeyAction::Restrict)
        } else if self.eat_kw("NO") {
            self.expect_kw("ACTION")?;
            Ok(ForeignKeyAction::NoAction)
        } else if self.eat_kw("CASCADE") {
            Ok(ForeignKeyAction::Cascade)
        } else if self.eat_kw("SET") {
            if self.eat_kw("NULL") {
                Ok(ForeignKeyAction::SetNull)
            } else if self.eat_kw("DEFAULT") {
                Ok(ForeignKeyAction::SetDefault)
            } else {
                Err(self.err(format!(
                    "expected NULL or DEFAULT after SET in FOREIGN KEY action, found {:?}",
                    self.peek()
                )))
            }
        } else {
            Err(self.err(format!(
                "expected RESTRICT, NO ACTION, CASCADE, SET NULL, or SET DEFAULT, found {:?}",
                self.peek()
            )))
        }
    }
}
