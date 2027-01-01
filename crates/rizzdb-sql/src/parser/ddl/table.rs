//! `CREATE TABLE`, `CREATE TABLE AS`, and foreign-key clause parsing.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use super::super::*;

struct CreateTableBuilder {
    columns: Vec<ParsedColumnDef>,
    primary_key: Vec<String>,
    primary_key_name: Option<String>,
    pk_clauses: usize,
    default_exprs: Vec<(String, String)>,
    checks: Vec<ParsedCheckConstraint>,
    unique_constraints: Vec<(Option<String>, Vec<String>)>,
    foreign_keys: Vec<ParsedForeignKey>,
    type_bounds: Vec<(String, ColumnTypeBound)>,
    auto_sequences: Vec<AutoSequenceCol>,
    seen_cols: rizzdb_core::FxSet<String>,
    constraint_count: usize,
}

impl CreateTableBuilder {
    fn new() -> Self {
        Self {
            columns: Vec::new(),
            primary_key: Vec::new(),
            primary_key_name: None,
            pk_clauses: 0,
            default_exprs: Vec::new(),
            checks: Vec::new(),
            unique_constraints: Vec::new(),
            foreign_keys: Vec::new(),
            type_bounds: Vec::new(),
            auto_sequences: Vec::new(),
            seen_cols: rizzdb_core::FxSet::new(),
            constraint_count: 0,
        }
    }
}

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
            return self.parse_create_table_as(name, if_not_exists, is_ctas_col_list);
        }
        self.expect(&Token::LParen)?;
        let mut b = CreateTableBuilder::new();
        loop {
            self.bump_nodes(1)?;
            self.parse_create_table_element(&mut b)?;
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        for pk_col in &b.primary_key {
            if let Some(col) = b.columns.iter_mut().find(|c| c.name == *pk_col) {
                col.nullable = false;
            }
        }
        let storage = self.parse_table_with_options()?;
        Ok(Statement::Utility(Utility::CreateTable(CreateTable {
            name,
            if_not_exists,
            columns: b.columns,
            primary_key: b.primary_key,
            primary_key_name: b.primary_key_name,
            storage,
            default_exprs: b.default_exprs,
            checks: b.checks,
            unique_constraints: b.unique_constraints,
            foreign_keys: b.foreign_keys,
            type_bounds: b.type_bounds,
            auto_sequences: b.auto_sequences,
        })))
    }

    fn parse_create_table_as(
        &mut self,
        name: rizzdb_core::ParsedObjectName,
        if_not_exists: bool,
        is_ctas_col_list: bool,
    ) -> Result<Statement> {
        let ctas_cols = if is_ctas_col_list {
            self.parse_paren_ident_list("CREATE TABLE AS")?
        } else {
            Vec::new()
        };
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
        Ok(Statement::Utility(Utility::CreateTableAs(CreateTableAs {
            name,
            if_not_exists,
            columns: ctas_cols,
            storage,
            query_sql,
            with_data,
        })))
    }

    fn parse_paren_ident_list(&mut self, context: &'static str) -> Result<Vec<String>> {
        self.expect(&Token::LParen)?;
        let mut cols = Vec::new();
        loop {
            self.bump_nodes(1)?;
            Limit::Columns.check(cols.len() + 1, || context.into())?;
            cols.push(self.parse_ident()?);
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(cols)
    }

    fn parse_create_table_element(&mut self, b: &mut CreateTableBuilder) -> Result<()> {
        let constraint_name = if self.eat_kw("CONSTRAINT") {
            Some(self.parse_ident()?)
        } else {
            None
        };
        if self.eat_kw("PRIMARY") {
            self.expect_kw("KEY")?;
            b.pk_clauses += 1;
            if b.pk_clauses > 1 {
                return Err(
                    self.err("CREATE TABLE cannot have more than one PRIMARY KEY constraint")
                );
            }
            b.primary_key_name = constraint_name;
            let cols = self.parse_paren_ident_list("PRIMARY KEY")?;
            Limit::Columns.check(b.primary_key.len() + cols.len(), || "PRIMARY KEY".into())?;
            b.primary_key.extend(cols);
        } else if self.eat_kw("UNIQUE") {
            b.constraint_count += 1;
            Limit::TableConstraints.check(b.constraint_count, || "CREATE TABLE".into())?;
            let cols = self.parse_paren_ident_list("UNIQUE constraint")?;
            b.unique_constraints.push((constraint_name, cols));
        } else if self.eat_kw("FOREIGN") {
            b.constraint_count += 1;
            Limit::TableConstraints.check(b.constraint_count, || "CREATE TABLE".into())?;
            self.expect_kw("KEY")?;
            let cols = self.parse_paren_ident_list("FOREIGN KEY")?;
            self.expect_kw("REFERENCES")?;
            b.foreign_keys
                .push(self.parse_references_clause(constraint_name, cols)?);
        } else if self.eat_kw("CHECK") {
            b.constraint_count += 1;
            Limit::TableConstraints.check(b.constraint_count, || "CREATE TABLE".into())?;
            b.checks.push(self.parse_check_constraint(constraint_name)?);
        } else if constraint_name.is_some() {
            return Err(self.err(format!(
                "expected PRIMARY KEY, UNIQUE, FOREIGN KEY, or CHECK after CONSTRAINT, found {:?}",
                self.peek()
            )));
        } else {
            self.parse_create_table_column(b)?;
        }
        Ok(())
    }

    fn parse_check_constraint(&mut self, name: Option<String>) -> Result<ParsedCheckConstraint> {
        self.expect(&Token::LParen)?;
        let start = self.pos;
        let _ = self.parse_expr()?;
        let end = self.pos;
        self.expect(&Token::RParen)?;
        Ok(ParsedCheckConstraint::new(
            name,
            self.slice_tokens(start, end),
        ))
    }

    fn parse_create_table_column(&mut self, b: &mut CreateTableBuilder) -> Result<()> {
        Limit::Columns.check(b.columns.len() + 1, || "CREATE TABLE".into())?;
        let col_name = self.parse_ident()?;
        if !b.seen_cols.insert(col_name.clone()) {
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
        if let Some(tb) = bound {
            b.type_bounds.push((col_name.clone(), tb));
        }
        let mut nullable = !is_serial;
        let mut has_default = false;
        let mut has_identity = false;
        if is_serial {
            let serial_dt = data_type.as_builtin().expect("SERIAL is built-in");
            b.auto_sequences.push(AutoSequenceCol {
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
                b.pk_clauses += 1;
                if b.pk_clauses > 1 {
                    return Err(
                        self.err("CREATE TABLE cannot have more than one PRIMARY KEY constraint")
                    );
                }
                b.primary_key_name = col_constraint_name;
                nullable = false;
                b.primary_key.push(col_name.clone());
            } else if self.eat_kw("UNIQUE") {
                b.constraint_count += 1;
                Limit::TableConstraints.check(b.constraint_count, || "CREATE TABLE".into())?;
                b.unique_constraints
                    .push((col_constraint_name, vec![col_name.clone()]));
            } else if self.eat_kw("REFERENCES") {
                b.constraint_count += 1;
                Limit::TableConstraints.check(b.constraint_count, || "CREATE TABLE".into())?;
                b.foreign_keys.push(
                    self.parse_references_clause(col_constraint_name, vec![col_name.clone()])?,
                );
            } else if self.eat_kw("GENERATED") {
                self.parse_column_identity(
                    b,
                    &col_name,
                    &data_type,
                    is_serial,
                    has_default,
                    &mut has_identity,
                    &mut nullable,
                )?;
            } else if self.eat_kw("DEFAULT") {
                if has_default || has_identity {
                    return Err(self.err(format!(
                        "column {col_name:?} has multiple DEFAULT/IDENTITY clauses"
                    )));
                }
                let start = self.pos;
                let _ = self.parse_expr()?;
                let end = self.pos;
                b.default_exprs
                    .push((col_name.clone(), self.slice_tokens(start, end)));
                has_default = true;
            } else if self.eat_kw("CHECK") {
                b.constraint_count += 1;
                Limit::TableConstraints.check(b.constraint_count, || "CREATE TABLE".into())?;
                b.checks
                    .push(self.parse_check_constraint(col_constraint_name)?);
            } else if col_constraint_name.is_some() {
                return Err(self.err(format!(
                    "expected column constraint after CONSTRAINT, found {:?}",
                    self.peek()
                )));
            } else {
                break;
            }
        }
        b.columns.push(ParsedColumnDef {
            name: col_name,
            data_type,
            nullable,
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_column_identity(
        &mut self,
        b: &mut CreateTableBuilder,
        col_name: &str,
        data_type: &SqlTypeName,
        is_serial: bool,
        has_default: bool,
        has_identity: &mut bool,
        nullable: &mut bool,
    ) -> Result<()> {
        if has_default || *has_identity || is_serial {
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
        let id_dt = data_type
            .as_builtin()
            .ok_or_else(|| self.err("identity column type must be smallint, integer, or bigint"))?;
        *nullable = false;
        *has_identity = true;
        b.auto_sequences.push(AutoSequenceCol {
            column: col_name.to_owned(),
            data_type: id_dt,
            identity: Some(kind),
            options: seq_opts,
        });
        Ok(())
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
