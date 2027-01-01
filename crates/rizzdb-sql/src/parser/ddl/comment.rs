//! `COMMENT ON ... IS { 'text' | NULL }` parser (`docs/internals/mvcc-and-transactions.md`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use super::*;
use crate::utility::CommentObject;

impl<'a> Parser<'a> {
    pub(in crate::parser) fn parse_comment(&mut self) -> Result<Statement> {
        self.expect_kw("ON")?;
        let target = if self.eat_kw("TABLE") {
            CommentObject::Table(self.parse_object_name()?)
        } else if self.eat_kw("COLUMN") {
            self.parse_comment_column_target()?
        } else if self.eat_kw("INDEX") {
            CommentObject::Index(self.parse_object_name()?)
        } else if self.eat_kw("VIEW") {
            CommentObject::View(self.parse_object_name()?)
        } else if self.eat_kw("SCHEMA") {
            CommentObject::Schema(self.parse_ident()?)
        } else if self.eat_kw("TYPE") {
            CommentObject::Type(self.parse_object_name()?)
        } else if self.eat_kw("CONSTRAINT") {
            let name = self.parse_ident()?;
            self.expect_kw("ON")?;
            let table = self.parse_object_name()?;
            CommentObject::Constraint { table, name }
        } else {
            let kind = self.parse_ident()?;
            return Err(Error::Unsupported {
                message: format!("COMMENT ON {} is not supported", kind.to_ascii_uppercase()),
            });
        };
        self.expect_kw("IS")?;
        let comment = if self.eat_kw("NULL") {
            None
        } else {
            match self.bump() {
                Some(Token::Str(text)) => Some(text),
                other => {
                    return Err(self.err(format!(
                        "expected string literal or NULL after COMMENT ON ... IS, found {other:?}"
                    )));
                }
            }
        };
        Ok(Statement::Utility(Utility::CommentOn { target, comment }))
    }

    fn parse_comment_column_target(&mut self) -> Result<CommentObject> {
        let first = self.parse_ident()?;
        if !self.consume_if(&Token::Dot) {
            return Err(self.err(
                "COMMENT ON COLUMN requires a qualified column name (table.column or schema.table.column)",
            ));
        }
        let second = self.parse_ident()?;
        if self.consume_if(&Token::Dot) {
            let column = self.parse_ident()?;
            Ok(CommentObject::Column {
                relation: rizzdb_core::ParsedObjectName::qualified(first, second),
                column,
            })
        } else {
            Ok(CommentObject::Column {
                relation: rizzdb_core::ParsedObjectName::unqualified(first),
                column: second,
            })
        }
    }
}
