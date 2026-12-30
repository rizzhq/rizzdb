//! DDL (`CREATE`, `ALTER`, `DROP`, `TRUNCATE`, `COMPACT`) and SQL data-type parsing.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use super::*;

impl<'a> Parser<'a> {
    pub(super) fn parse_create(&mut self) -> Result<Statement> {
        let or_replace = if self.eat_kw("OR") {
            self.expect_kw("REPLACE")?;
            true
        } else {
            false
        };
        if self.eat_kw("VIEW") {
            let name = self.parse_table_name()?;
            let columns = if self.consume_if(&Token::LParen) {
                let mut cols = Vec::new();
                loop {
                    Limit::Columns.check(cols.len() + 1, || "CREATE VIEW".into())?;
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
            let query_start = self.pos;
            let _query = self.parse_select()?;
            let query_end = self.pos;
            if self.tokens[query_start..query_end]
                .iter()
                .any(|t| matches!(t, Token::Param(_)))
            {
                return Err(self.err("CREATE VIEW cannot contain query parameters"));
            }
            let query_sql = self.slice_tokens(query_start, query_end);
            return Ok(Statement::Utility(Utility::CreateView(CreateView {
                name,
                or_replace,
                columns,
                query_sql,
            })));
        }
        if or_replace {
            return Err(self.err("OR REPLACE is only supported for VIEW"));
        }
        if self.eat_kw("TYPE") {
            return self.parse_create_type();
        }
        if self.eat_kw("SCHEMA") {
            let if_not_exists = if self.eat_kw("IF") {
                self.expect_kw("NOT")?;
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let name = self.parse_ident()?;
            if self.eat_kw("AUTHORIZATION") {
                let _ = self.parse_ident()?;
            }
            return Ok(Statement::Utility(Utility::CreateSchema {
                name,
                if_not_exists,
            }));
        }
        if self.eat_kw("SEQUENCE") {
            return self.parse_create_sequence();
        }
        if self.eat_kw("TABLE") {
            let if_not_exists = if self.eat_kw("IF") {
                self.expect_kw("NOT")?;
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let name = self.parse_table_name()?;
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
            let mut pk_clauses = 0usize;
            let mut default_exprs: Vec<(String, String)> = Vec::new();
            let mut checks: Vec<CheckConstraint> = Vec::new();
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
                        return Err(self
                            .err("CREATE TABLE cannot have more than one PRIMARY KEY constraint"));
                    }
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
                    checks.push(CheckConstraint::new(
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
                                return Err(
                                    self.err("expected ALWAYS or BY DEFAULT after GENERATED")
                                );
                            };
                            self.expect_kw("AS")?;
                            self.expect_kw("IDENTITY")?;
                            let mut seq_opts = SequenceOptions::default();
                            if self.consume_if(&Token::LParen) {
                                seq_opts = self.parse_sequence_options(false)?;
                                self.expect(&Token::RParen)?;
                            }
                            let id_dt = data_type.as_builtin().ok_or_else(|| {
                                self.err(
                                    "identity column type must be smallint, integer, or bigint",
                                )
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
                            checks.push(CheckConstraint::new(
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
            return Ok(Statement::Utility(Utility::CreateTable(CreateTable {
                name,
                if_not_exists,
                columns,
                primary_key,
                storage,
                default_exprs,
                checks,
                unique_constraints,
                foreign_keys,
                type_bounds,
                auto_sequences,
            })));
        }
        let unique = self.eat_kw("UNIQUE");
        let prefix_fulltext = self.eat_kw("FULLTEXT");
        let mut fulltext = prefix_fulltext;
        if self.eat_kw("INDEX") {
            let if_not_exists = if self.eat_kw("IF") {
                self.expect_kw("NOT")?;
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let name = self.parse_ident()?;
            self.expect_kw("ON")?;
            let table = self.parse_table_name()?;
            let mut bitmap = false;
            if self.eat_kw("USING") {
                if self.eat_kw("BITMAP") {
                    if prefix_fulltext {
                        return Err(self.err("FULLTEXT index cannot use USING BITMAP"));
                    }
                    bitmap = true;
                } else if self.eat_kw("ORDERED") {
                    if prefix_fulltext {
                        return Err(self.err("FULLTEXT index cannot use USING ORDERED"));
                    }
                    bitmap = false;
                } else if self.eat_kw("FULLTEXT") {
                    bitmap = false;
                    fulltext = true;
                } else {
                    return Err(self.err("expected BITMAP, ORDERED, or FULLTEXT after USING"));
                }
            }
            self.expect(&Token::LParen)?;
            let mut columns = Vec::new();
            let mut desc = Vec::new();
            let mut has_explicit_dir = false;
            let mut bands = Vec::new();
            loop {
                columns.push(self.parse_ident()?);
                let is_desc = if self.eat_kw("DESC") {
                    has_explicit_dir = true;
                    true
                } else if self.eat_kw("ASC") {
                    has_explicit_dir = true;
                    false
                } else {
                    false
                };
                desc.push(is_desc);
                bands.push(if self.eat_kw("BANDS") {
                    self.expect(&Token::LParen)?;
                    let mut bounds = vec![self.parse_literal()?];
                    while self.consume_if(&Token::Comma) {
                        bounds.push(self.parse_literal()?);
                    }
                    self.expect(&Token::RParen)?;
                    Some(bounds)
                } else {
                    None
                });
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            if !bitmap && bands.iter().any(Option::is_some) {
                return Err(self.err("BANDS only on a BITMAP index's column"));
            }
            if (bitmap || fulltext) && has_explicit_dir {
                return Err(self.err("ASC/DESC only on an ORDERED index's column"));
            }
            if bitmap && unique {
                return Err(self.err("BITMAP index cannot be UNIQUE"));
            }
            if fulltext && unique {
                return Err(self.err("FULLTEXT index cannot be UNIQUE"));
            }
            return Ok(Statement::Utility(Utility::CreateIndex(CreateIndex {
                name,
                if_not_exists,
                table,
                columns,
                desc,
                bands,
                unique,
                bitmap,
                fulltext,
            })));
        }
        Err(self.err(format!("unexpected token after CREATE: {:?}", self.peek())))
    }

    pub(super) fn parse_references_clause(
        &mut self,
        name: Option<String>,
        columns: Vec<String>,
    ) -> Result<ParsedForeignKey> {
        let parent_table = self.parse_table_name()?;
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

    pub(super) fn parse_fk_action(&mut self) -> Result<ForeignKeyAction> {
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
                Err(Error::Unsupported {
                    message: "ON DELETE/UPDATE SET DEFAULT is not supported".to_owned(),
                })
            } else {
                Err(self.err(format!(
                    "expected NULL after SET in FOREIGN KEY action, found {:?}",
                    self.peek()
                )))
            }
        } else {
            Err(self.err(format!(
                "expected RESTRICT, NO ACTION, CASCADE, or SET NULL, found {:?}",
                self.peek()
            )))
        }
    }

    pub(super) fn parse_drop(&mut self) -> Result<Statement> {
        if self.eat_kw("TYPE") {
            return self.parse_drop_type();
        }
        if self.eat_kw("INDEX") {
            let name = self.parse_ident()?;
            return Ok(Statement::Utility(Utility::DropIndex { name }));
        }
        if self.eat_kw("TABLE") {
            let if_exists = if self.eat_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let name = self.parse_table_name()?;
            let cascade = if self.eat_kw("CASCADE") {
                true
            } else {
                let _ = self.eat_kw("RESTRICT");
                false
            };
            return Ok(Statement::Utility(Utility::DropTable {
                name,
                if_exists,
                cascade,
            }));
        }
        if self.eat_kw("VIEW") {
            let if_exists = if self.eat_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let mut names = Vec::new();
            loop {
                names.push(self.parse_table_name()?);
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
            return Ok(Statement::Utility(Utility::DropView {
                names,
                if_exists,
                cascade,
            }));
        }
        if self.eat_kw("SCHEMA") {
            let if_exists = if self.eat_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let mut names = Vec::new();
            loop {
                names.push(self.parse_ident()?);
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
            return Ok(Statement::Utility(Utility::DropSchema {
                names,
                if_exists,
                cascade,
            }));
        }
        if self.eat_kw("SEQUENCE") {
            let if_exists = if self.eat_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let mut names = Vec::new();
            loop {
                names.push(self.parse_table_name()?);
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
            return Ok(Statement::Utility(Utility::DropSequence {
                names,
                if_exists,
                cascade,
            }));
        }
        Err(Error::Unsupported {
            message: format!("DROP {:?} is not supported yet", self.peek()),
        })
    }

    #[inline(never)]
    pub(super) fn parse_create_sequence(&mut self) -> Result<Statement> {
        let if_not_exists = if self.eat_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        let name = self.parse_table_name()?;
        let options = self.parse_sequence_options(false)?;
        Ok(Statement::Utility(Utility::CreateSequence(
            CreateSequence {
                name,
                if_not_exists,
                options,
            },
        )))
    }

    #[inline(never)]
    pub(super) fn parse_signed_i64(&mut self, label: &str) -> Result<i64> {
        let neg = self.consume_if(&Token::Minus);
        if !neg {
            let _ = self.consume_if(&Token::Plus);
        }
        match self.bump() {
            Some(Token::Int(v)) => {
                if neg {
                    if v == i64::MIN.unsigned_abs() {
                        Ok(i64::MIN)
                    } else {
                        i64::try_from(v)
                            .map(|n| -n)
                            .map_err(|_| self.err(format!("{label} out of BIGINT range")))
                    }
                } else {
                    i64::try_from(v).map_err(|_| self.err(format!("{label} out of BIGINT range")))
                }
            }
            other => Err(self.err(format!("expected integer for {label}, found {other:?}"))),
        }
    }

    #[inline(never)]
    pub(super) fn parse_sequence_options(
        &mut self,
        allow_restart: bool,
    ) -> Result<SequenceOptions> {
        let mut opts = SequenceOptions::default();
        loop {
            if self.eat_kw("AS") {
                let dt = self.parse_data_type()?;
                let _ = rizzdb_core::SequenceDef::type_limits(dt)?;
                opts.data_type = Some(dt);
            } else if self.eat_kw("INCREMENT") {
                let _ = self.eat_kw("BY");
                opts.increment = Some(self.parse_signed_i64("INCREMENT")?);
            } else if self.eat_kw("MINVALUE") {
                opts.min_value = Some(Some(self.parse_signed_i64("MINVALUE")?));
            } else if self.eat_kw("NOMINVALUE") {
                opts.min_value = Some(None);
            } else if self.eat_kw("MAXVALUE") {
                opts.max_value = Some(Some(self.parse_signed_i64("MAXVALUE")?));
            } else if self.eat_kw("NOMAXVALUE") {
                opts.max_value = Some(None);
            } else if self.eat_kw("START") {
                let _ = self.eat_kw("WITH");
                opts.start_value = Some(self.parse_signed_i64("START")?);
            } else if allow_restart && self.eat_kw("RESTART") {
                let has_with = self.eat_kw("WITH");
                if has_with
                    || matches!(
                        self.peek(),
                        Some(Token::Int(_) | Token::Minus | Token::Plus)
                    )
                {
                    opts.restart = Some(Some(self.parse_signed_i64("RESTART")?));
                } else {
                    opts.restart = Some(None);
                }
            } else if self.eat_kw("CACHE") {
                opts.cache = Some(self.parse_signed_i64("CACHE")?);
            } else if self.eat_kw("CYCLE") {
                opts.cycle = Some(true);
            } else if self.eat_kw("NOCYCLE") {
                opts.cycle = Some(false);
            } else if self.eat_kw("NO") {
                if self.eat_kw("MINVALUE") {
                    opts.min_value = Some(None);
                } else if self.eat_kw("MAXVALUE") {
                    opts.max_value = Some(None);
                } else if self.eat_kw("CYCLE") {
                    opts.cycle = Some(false);
                } else {
                    return Err(self.err(format!(
                        "expected MINVALUE, MAXVALUE, or CYCLE after NO, found {:?}",
                        self.peek()
                    )));
                }
            } else if self.eat_kw("OWNED") {
                self.expect_kw("BY")?;
                if self.eat_kw("NONE") {
                    opts.owned_by = Some(None);
                } else {
                    let first = self.parse_ident()?;
                    self.expect(&Token::Dot)?;
                    let second = self.parse_ident()?;
                    if self.consume_if(&Token::Dot) {
                        let col = self.parse_ident()?;
                        let tbl = rizzdb_core::make_schema_key(&first, &second);
                        opts.owned_by = Some(Some((tbl, col)));
                    } else {
                        opts.owned_by = Some(Some((first, second)));
                    }
                }
            } else {
                break;
            }
        }
        Ok(opts)
    }

    pub(super) fn parse_table_with_options(&mut self) -> Result<Option<rizzdb_core::TableStorage>> {
        let mut storage = None;
        if self.eat_kw("WITH") {
            self.expect(&Token::LParen)?;
            loop {
                self.bump_nodes(1)?;
                let opt = self.parse_ident()?;
                self.expect(&Token::Eq)?;
                let val = match self.bump() {
                    Some(Token::Str(s)) => s,
                    Some(Token::Ident(s)) => s,
                    other => {
                        return Err(self.err(format!(
                            "expected option value for '{opt}', found {other:?}"
                        )));
                    }
                };
                if opt.eq_ignore_ascii_case("storage") {
                    storage = match val.to_ascii_lowercase().as_str() {
                        "row" | "lsm" => Some(rizzdb_core::TableStorage::Lsm),
                        "column" | "col" => Some(rizzdb_core::TableStorage::Column),
                        _ => {
                            return Err(self.err(format!(
                                "unknown storage '{val}' (expected 'row' or 'column')"
                            )));
                        }
                    };
                } else {
                    return Err(self.err(format!("unknown table option '{opt}'")));
                }
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        }
        Ok(storage)
    }

    pub(super) fn parse_alter(&mut self) -> Result<Statement> {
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
            let name = self.parse_table_name()?;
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
        let table = self.parse_table_name()?;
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
            ops.push(self.parse_alter_table_action(&table)?);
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
                check: CheckConstraint {
                    name,
                    expr: self.slice_tokens(start, end),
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
                inline_checks.push(CheckConstraint::new(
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

    pub(super) fn parse_truncate(&mut self) -> Result<Statement> {
        let _ = self.eat_kw("TABLE");
        let table = self.parse_table_name()?;
        let mut restart_identity = false;
        if self.eat_kw("RESTART") {
            self.expect_kw("IDENTITY")?;
            restart_identity = true;
        } else if self.eat_kw("CONTINUE") {
            self.expect_kw("IDENTITY")?;
        }
        let cascade = if self.eat_kw("CASCADE") {
            true
        } else {
            let _ = self.eat_kw("RESTRICT");
            false
        };
        Ok(Statement::Utility(Utility::Truncate {
            table,
            restart_identity,
            cascade,
        }))
    }

    pub(super) fn parse_compact(&mut self) -> Result<Statement> {
        let _ = self.eat_kw("TABLE");
        let table = self.parse_table_name()?;
        Ok(Statement::Utility(Utility::CompactTable { table }))
    }

    pub(super) fn parse_analyze(&mut self) -> Result<Statement> {
        // Optional PostgreSQL `( option [, ...] )` or `VERBOSE` flag.
        if self.consume_if(&Token::LParen) {
            while self.peek().is_some() && self.peek() != Some(&Token::RParen) {
                let opt = self.parse_ident()?;
                let opt_upper = opt.to_ascii_uppercase();
                match opt_upper.as_str() {
                    "VERBOSE" | "SKIP_LOCKED" => {
                        let _ = self.eat_kw("TRUE")
                            || self.eat_kw("FALSE")
                            || self.eat_kw("ON")
                            || self.eat_kw("OFF");
                    }
                    _ => {
                        return Err(self.err(format!("unsupported ANALYZE option {opt:?}")));
                    }
                }
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        } else {
            let _ = self.eat_kw("VERBOSE");
        }
        let mut targets = Vec::new();
        while !matches!(self.peek(), None | Some(Token::Semicolon)) {
            let table = self.parse_table_name()?;
            let mut cols = Vec::new();
            if self.consume_if(&Token::LParen) {
                loop {
                    cols.push(self.parse_ident()?);
                    if !self.consume_if(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
            }
            targets.push((table, cols));
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
        Ok(Statement::Utility(Utility::Analyze { targets }))
    }

    pub(super) fn parse_data_type(&mut self) -> Result<DataType> {
        self.parse_column_data_type_with_bound().map(|(dt, _)| dt)
    }

    pub(super) fn parse_column_data_type_with_bound(
        &mut self,
    ) -> Result<(DataType, Option<ColumnTypeBound>)> {
        let (dt, bound) = self.parse_data_type_with_bound()?;
        let mut array_dims = 0usize;
        loop {
            if self.consume_if(&Token::LBracket) {
                // Accept optional dimension length like `INT[3]` (PostgreSQL ignores declared bounds).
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
            let arr_dt = DataType::array_of(dt)
                .ok_or_else(|| self.err(format!("cannot create array of type {dt:?}")))?;
            Ok((arr_dt, None))
        } else {
            Ok((dt, bound))
        }
    }

    pub(super) fn parse_data_type_with_bound(
        &mut self,
    ) -> Result<(DataType, Option<ColumnTypeBound>)> {
        // Accept optional `pg_catalog.` schema qualifier before built-in type names (ADR-0057).
        if self.is_kw("PG_CATALOG") && self.peek_next() == Some(&Token::Dot) {
            self.pos += 2;
        }
        let save = self.pos;
        if let Some(res) = self.try_parse_builtin_data_type_with_bound()? {
            return Ok(res);
        }
        self.pos = save;
        let name = self.parse_ident()?;
        Err(self.err(format!("unknown data type {name:?}")))
    }

    pub(super) fn try_parse_builtin_data_type_with_bound(
        &mut self,
    ) -> Result<Option<(DataType, Option<ColumnTypeBound>)>> {
        let name = self.parse_ident()?;
        // Multi-word standard PostgreSQL type spellings.
        if name.eq_ignore_ascii_case("DOUBLE") {
            let _ = self.eat_kw("PRECISION");
            return Ok(Some((DataType::Float64, None)));
        }
        if name.eq_ignore_ascii_case("CHARACTER") {
            let varying = self.eat_kw("VARYING");
            let len = self.parse_optional_type_len(if varying {
                "character varying"
            } else {
                "character"
            })?;
            let bound = if varying {
                len.map(ColumnTypeBound::Varchar)
            } else {
                Some(ColumnTypeBound::Char(len.unwrap_or(1)))
            };
            return Ok(Some((DataType::Text, bound)));
        }
        if name.eq_ignore_ascii_case("VARCHAR") {
            let len = self.parse_optional_type_len("character varying")?;
            return Ok(Some((DataType::Text, len.map(ColumnTypeBound::Varchar))));
        }
        if name.eq_ignore_ascii_case("CHAR") {
            let len = self.parse_optional_type_len("character")?;
            return Ok(Some((
                DataType::Text,
                Some(ColumnTypeBound::Char(len.unwrap_or(1))),
            )));
        }
        if name.eq_ignore_ascii_case("BPCHAR") {
            let len = self.parse_optional_type_len("character")?;
            return Ok(Some((DataType::Text, len.map(ColumnTypeBound::Char))));
        }
        if name.eq_ignore_ascii_case("TIMESTAMP") {
            let _ = self.parse_optional_type_len("timestamp")?;
            let with_tz = if self.eat_kw("WITH") {
                self.expect_kw("TIME")?;
                self.expect_kw("ZONE")?;
                true
            } else if self.eat_kw("WITHOUT") {
                self.expect_kw("TIME")?;
                self.expect_kw("ZONE")?;
                false
            } else {
                false
            };
            return Ok(Some((
                if with_tz {
                    DataType::Timestamptz
                } else {
                    DataType::from_sql_name("TIMESTAMP").expect("TIMESTAMP is a core type")
                },
                None,
            )));
        }
        if name.eq_ignore_ascii_case("TIMESTAMPTZ") {
            let _ = self.parse_optional_type_len("timestamp")?;
            return Ok(Some((DataType::Timestamptz, None)));
        }
        if name.eq_ignore_ascii_case("TIME") {
            let _ = self.parse_optional_type_len("time")?;
            if self.eat_kw("WITH") {
                self.expect_kw("TIME")?;
                self.expect_kw("ZONE")?;
                return Err(Error::Unsupported {
                    message: "TIME WITH TIME ZONE (timetz) is not supported; use TIME WITHOUT TIME ZONE or TIMESTAMPTZ".to_owned(),
                });
            }
            if self.eat_kw("WITHOUT") {
                self.expect_kw("TIME")?;
                self.expect_kw("ZONE")?;
            }
            return Ok(Some((DataType::Time, None)));
        }
        if name.eq_ignore_ascii_case("TIMETZ") {
            let _ = self.parse_optional_type_len("time")?;
            return Err(Error::Unsupported {
                message: "TIME WITH TIME ZONE (timetz) is not supported; use TIME WITHOUT TIME ZONE or TIMESTAMPTZ".to_owned(),
            });
        }
        if name.eq_ignore_ascii_case("INTERVAL") {
            if self.peek() == Some(&Token::LParen) {
                let _ = self.parse_optional_type_len("interval")?;
            } else {
                let _ = self.parse_optional_interval_fields()?;
                if self.peek() == Some(&Token::LParen) {
                    let _ = self.parse_optional_type_len("interval")?;
                }
            }
            return Ok(Some((DataType::Interval, None)));
        }
        if let Some(dt) = DataType::from_sql_name(&name) {
            return Ok(Some((dt, None)));
        }
        if name.eq_ignore_ascii_case("DECIMAL") || name.eq_ignore_ascii_case("NUMERIC") {
            if !self.consume_if(&Token::LParen) {
                return DataType::decimal(18, 6).map(|dt| Some((dt, None)));
            }
            let parse_mod_int = |p: &mut Self, label: &str| -> Result<(bool, u64)> {
                let neg = p.consume_if(&Token::Minus);
                match p.bump() {
                    Some(Token::Int(v)) => Ok((neg, v)),
                    Some(Token::Decimal(s))
                        if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) =>
                    {
                        Ok((neg, u64::MAX))
                    }
                    other => Err(p.err(format!("expected {label}, found {other:?}"))),
                }
            };
            let (p_neg, p_mag) = parse_mod_int(self, "precision")?;
            let (s_neg, s_mag) = if self.consume_if(&Token::Comma) {
                parse_mod_int(self, "scale")?
            } else {
                (false, 0)
            };
            self.expect(&Token::RParen)?;
            let bad_param = || Error::InvalidParameterValue {
                message: format!(
                    "Decimal({}{p_mag}, {}{s_mag}): needs 1 ≤ p ≤ {} and s ≤ p",
                    if p_neg { "-" } else { "" },
                    if s_neg { "-" } else { "" },
                    rizzdb_core::types::MAX_DECIMAL_PRECISION
                ),
            };
            if p_neg || s_neg {
                return Err(bad_param());
            }
            let precision = u8::try_from(p_mag).map_err(|_| bad_param())?;
            let scale = u8::try_from(s_mag).map_err(|_| bad_param())?;
            return DataType::decimal(precision, scale).map(|dt| Some((dt, None)));
        }
        Ok(None)
    }

    /// Parses an optional PostgreSQL `INTERVAL` field qualifier (`YEAR`, `YEAR TO MONTH`,
    /// `DAY TO SECOND`, etc.), returning `None` if no qualifier keyword is present.
    pub(super) fn parse_optional_interval_fields(
        &mut self,
    ) -> Result<Option<rizzdb_core::IntervalFields>> {
        use rizzdb_core::IntervalFields;
        if self.eat_kw("YEAR") {
            if self.eat_kw("TO") {
                self.expect_kw("MONTH")?;
                return Ok(Some(IntervalFields::YearToMonth));
            }
            return Ok(Some(IntervalFields::Year));
        }
        if self.eat_kw("MONTH") {
            return Ok(Some(IntervalFields::Month));
        }
        if self.eat_kw("DAY") {
            if self.eat_kw("TO") {
                if self.eat_kw("HOUR") {
                    return Ok(Some(IntervalFields::DayToHour));
                }
                if self.eat_kw("MINUTE") {
                    return Ok(Some(IntervalFields::DayToMinute));
                }
                if self.eat_kw("SECOND") {
                    return Ok(Some(IntervalFields::DayToSecond));
                }
                return Err(self.err("expected HOUR, MINUTE, or SECOND after DAY TO"));
            }
            return Ok(Some(IntervalFields::Day));
        }
        if self.eat_kw("HOUR") {
            if self.eat_kw("TO") {
                if self.eat_kw("MINUTE") {
                    return Ok(Some(IntervalFields::HourToMinute));
                }
                if self.eat_kw("SECOND") {
                    return Ok(Some(IntervalFields::HourToSecond));
                }
                return Err(self.err("expected MINUTE or SECOND after HOUR TO"));
            }
            return Ok(Some(IntervalFields::Hour));
        }
        if self.eat_kw("MINUTE") {
            if self.eat_kw("TO") {
                self.expect_kw("SECOND")?;
                return Ok(Some(IntervalFields::MinuteToSecond));
            }
            return Ok(Some(IntervalFields::Minute));
        }
        if self.eat_kw("SECOND") {
            return Ok(Some(IntervalFields::Second));
        }
        Ok(None)
    }

    pub(super) fn parse_optional_type_len(&mut self, type_label: &str) -> Result<Option<u32>> {
        if !self.consume_if(&Token::LParen) {
            return Ok(None);
        }
        let neg = self.consume_if(&Token::Minus);
        let mag = match self.bump() {
            Some(Token::Int(v)) => v,
            Some(Token::Decimal(s)) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
                u64::MAX
            }
            other => {
                return Err(self.err(format!("expected type length integer, found {other:?}")));
            }
        };
        self.expect(&Token::RParen)?;
        if matches!(type_label, "timestamp" | "time" | "interval") {
            if neg || mag > 6 {
                return Err(Error::InvalidParameterValue {
                    message: format!(
                        "{}({}{mag}): precision must be 0..=6",
                        type_label.to_ascii_uppercase(),
                        if neg { "-" } else { "" }
                    ),
                });
            }
            return Ok(Some(mag as u32));
        }
        let max_len = match type_label {
            "character" => rizzdb_core::MAX_CHAR_LEN,
            "character varying" => rizzdb_core::MAX_VARCHAR_LEN,
            _ => rizzdb_core::MAX_VARCHAR_LEN,
        };
        if neg || mag == 0 {
            return Err(Error::InvalidParameterValue {
                message: format!(
                    "length for type {type_label} must be at least 1 (got {}{mag})",
                    if neg { "-" } else { "" }
                ),
            });
        }
        if mag > u64::from(max_len) {
            return Err(Error::InvalidParameterValue {
                message: format!(
                    "length for type {type_label} cannot exceed {max_len} (got {mag})"
                ),
            });
        }
        Ok(Some(mag as u32))
    }
}
