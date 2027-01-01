//! DDL (`CREATE`, `ALTER`, `DROP`, `TRUNCATE`, `COMPACT`, `ANALYZE`) and SQL data-type parsing.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

mod alter;
mod comment;
mod index;
mod table;
mod types;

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
            return self.parse_create_view(or_replace);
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
            return self.parse_create_table();
        }
        let unique = self.eat_kw("UNIQUE");
        let prefix_fulltext = self.eat_kw("FULLTEXT");
        if self.eat_kw("INDEX") {
            return self.parse_create_index(unique, prefix_fulltext);
        }
        Err(self.err(format!("unexpected token after CREATE: {:?}", self.peek())))
    }

    fn parse_create_view(&mut self, or_replace: bool) -> Result<Statement> {
        let name = self.parse_object_name()?;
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
        Ok(Statement::Utility(Utility::CreateView(CreateView {
            name,
            or_replace,
            columns,
            query_sql,
        })))
    }

    pub(super) fn parse_drop(&mut self) -> Result<Statement> {
        if self.eat_kw("TYPE") {
            return self.parse_drop_type();
        }
        if self.eat_kw("INDEX") {
            let if_exists = if self.eat_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let name = self.parse_object_name()?;
            let cascade = if self.eat_kw("CASCADE") {
                true
            } else {
                let _ = self.eat_kw("RESTRICT");
                false
            };
            return Ok(Statement::Utility(Utility::DropIndex {
                name,
                if_exists,
                cascade,
            }));
        }
        if self.eat_kw("TABLE") {
            let if_exists = if self.eat_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let name = self.parse_object_name()?;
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
        let name = self.parse_object_name()?;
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
                        let tbl = rizzdb_core::ParsedObjectName::qualified(first, second);
                        opts.owned_by = Some(Some((tbl, col)));
                    } else {
                        opts.owned_by = Some(Some((
                            rizzdb_core::ParsedObjectName::unqualified(first),
                            second,
                        )));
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

    pub(super) fn parse_truncate(&mut self) -> Result<Statement> {
        let _ = self.eat_kw("TABLE");
        let mut tables = Vec::new();
        loop {
            let _ = self.eat_kw("ONLY");
            tables.push(self.parse_object_name()?);
            if !self.consume_if(&Token::Comma) {
                break;
            }
        }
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
            tables,
            restart_identity,
            cascade,
        }))
    }

    pub(super) fn parse_compact(&mut self) -> Result<Statement> {
        let _ = self.eat_kw("TABLE");
        let table = self.parse_object_name()?;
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
            let table = self.parse_object_name()?;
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
}
