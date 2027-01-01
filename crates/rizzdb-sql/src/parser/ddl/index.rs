//! `CREATE INDEX` parsing (`ADR-0029`, `docs/internals/indexes-and-segments.md`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use crate::utility::ParsedIndexKey;

use super::super::*;

impl<'a> Parser<'a> {
    pub(super) fn parse_create_index(
        &mut self,
        unique: bool,
        prefix_fulltext: bool,
    ) -> Result<Statement> {
        let mut fulltext = prefix_fulltext;
        let if_not_exists = if self.eat_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        let name = self.parse_ident()?;
        self.expect_kw("ON")?;
        let table = self.parse_object_name()?;
        let mut bitmap = false;
        if self.eat_kw("USING") {
            if self.eat_kw("BITMAP") {
                if prefix_fulltext {
                    return Err(self.err("FULLTEXT index cannot use USING BITMAP"));
                }
                bitmap = true;
            } else if self.eat_kw("ORDERED") || self.eat_kw("BTREE") {
                if prefix_fulltext {
                    return Err(self.err("FULLTEXT index cannot use USING ORDERED"));
                }
                bitmap = false;
            } else if self.eat_kw("FULLTEXT") {
                bitmap = false;
                fulltext = true;
            } else {
                return Err(self.err("expected BITMAP, ORDERED, BTREE, or FULLTEXT after USING"));
            }
        }
        self.expect(&Token::LParen)?;
        let mut keys = Vec::new();
        let mut desc = Vec::new();
        let mut has_explicit_dir = false;
        let mut bands = Vec::new();
        loop {
            self.bump_nodes(1)?;
            let key = self.parse_create_index_key()?;
            keys.push(key);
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
        if self.eat_kw("INCLUDE") {
            self.expect(&Token::LParen)?;
            let mut has_expr = false;
            loop {
                self.bump_nodes(1)?;
                if self.peek() == Some(&Token::LParen)
                    || (matches!(self.peek(), Some(Token::Ident(_) | Token::QuotedIdent(_)))
                        && self.peek_next() == Some(&Token::LParen))
                {
                    let _ = self.parse_expr()?;
                    has_expr = true;
                } else {
                    let _ = self.parse_ident()?;
                    if !matches!(self.peek(), Some(Token::Comma | Token::RParen)) {
                        has_expr = true;
                    }
                }
                if !self.consume_if(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            return Err(Error::Unsupported {
                message: if has_expr {
                    "expressions are not supported in included columns".to_owned()
                } else {
                    "INCLUDE columns are not supported in CREATE INDEX".to_owned()
                },
            });
        }
        let predicate = if self.eat_kw("WHERE") {
            let pred_start = self.pos;
            let _ = self.parse_expr()?;
            let pred_end = self.pos;
            if self.tokens[pred_start..pred_end]
                .iter()
                .any(|t| matches!(t, Token::Param(_)))
            {
                return Err(Error::InvalidSchema {
                    kind: rizzdb_core::SchemaErrorKind::InvalidObjectDefinition,
                    message: "cannot use query parameters in index predicate".to_owned(),
                });
            }
            Some(self.slice_tokens(pred_start, pred_end))
        } else {
            None
        };
        if !bitmap && bands.iter().any(Option::is_some) {
            return Err(self.err("BANDS only on a BITMAP index's column"));
        }
        if (bitmap || fulltext) && has_explicit_dir {
            return Err(self.err("ASC/DESC only on an ORDERED index's column"));
        }
        if (bitmap || fulltext) && keys.iter().any(|k| matches!(k, ParsedIndexKey::Expr(_))) {
            return Err(Error::Unsupported {
                message: "expression keys are only supported on ORDERED indexes".to_owned(),
            });
        }
        if (bitmap || fulltext) && predicate.is_some() {
            return Err(Error::Unsupported {
                message: "WHERE partial-index predicates are only supported on ORDERED indexes"
                    .to_owned(),
            });
        }
        if bitmap && unique {
            return Err(self.err("BITMAP index cannot be UNIQUE"));
        }
        if fulltext && unique {
            return Err(self.err("FULLTEXT index cannot be UNIQUE"));
        }
        Ok(Statement::Utility(Utility::CreateIndex(CreateIndex {
            name,
            if_not_exists,
            table,
            keys,
            desc,
            bands,
            predicate,
            unique,
            bitmap,
            fulltext,
        })))
    }

    /// Parses one `CREATE INDEX` key element: plain column, parenthesized `(expr)` (normalizing
    /// single unqualified `(col)` to [`ParsedIndexKey::Column`]), or bare function call
    /// `func(...)` (`docs/internals/indexes-and-segments.md`).
    fn parse_create_index_key(&mut self) -> Result<ParsedIndexKey> {
        if self.peek() == Some(&Token::LParen) {
            let start = self.pos;
            let expr = self.parse_primary()?;
            let end = self.pos;
            if self.tokens[start..end]
                .iter()
                .any(|t| matches!(t, Token::Param(_)))
            {
                return Err(Error::InvalidSchema {
                    kind: rizzdb_core::SchemaErrorKind::InvalidObjectDefinition,
                    message: "cannot use query parameters in index expression".to_owned(),
                });
            }
            if let SqlExpr::Column(ColRef {
                table: None,
                ref column,
            }) = expr
            {
                return Ok(ParsedIndexKey::Column(column.clone()));
            }
            return Ok(ParsedIndexKey::Expr(self.slice_tokens(start, end)));
        }
        let is_func_call = matches!(self.peek(), Some(Token::Ident(_) | Token::QuotedIdent(_)))
            && self.peek_next() == Some(&Token::LParen);
        if is_func_call {
            let start = self.pos;
            let _ = self.parse_primary()?;
            let end = self.pos;
            if self.tokens[start..end]
                .iter()
                .any(|t| matches!(t, Token::Param(_)))
            {
                return Err(Error::InvalidSchema {
                    kind: rizzdb_core::SchemaErrorKind::InvalidObjectDefinition,
                    message: "cannot use query parameters in index expression".to_owned(),
                });
            }
            return Ok(ParsedIndexKey::Expr(self.slice_tokens(start, end)));
        }
        Ok(ParsedIndexKey::Column(self.parse_ident()?))
    }
}
