//! The type and value agreement oracle (feature `testing`; target architecture section 7):
//! every statement that returns rows is described on the same snapshot and its result checked
//! against the description (`rizzdb_core::result::check_type_agreement`). A disagreement
//! panics, naming the statement: a description that differs from the rows, or a value its
//! column's type does not admit, is a defect wherever a test meets it.

use rizzdb_core::result::ResultSet;
use rizzdb_core::result::{check_batch_agreement, check_declared_columns, check_type_agreement};
use rizzdb_core::{DataType, Value};

use rizzdb_sql::{Parsed, StatementKind};

use super::{StreamItem, describe, pg_catalog};
use crate::reader::{Reader, ReaderCatalog};

/// The statement's described output columns on `reader` as execution binds it: with its
/// parameters typed by their values (text and NULL untyped). `Err` is a failed
/// describe's message.
pub(super) fn described(
    reader: &impl Reader,
    stmt: &Parsed,
    params: &[Value],
) -> Result<Option<Vec<(String, DataType)>>, String> {
    let cat = pg_catalog::CatalogReader::new(reader);
    let hints = value_hints(params);
    let described = describe::describe(
        &ReaderCatalog(&cat),
        &stmt.with_param_count(params.len()),
        &hints,
    )
    .map(|d| d.columns)
    .map_err(|e| e.to_string())?;
    if let (StatementKind::Query, Some(cols)) = (stmt.kind(), &described) {
        bound_once(&ReaderCatalog(&cat), stmt, &hints, cols)?;
    }
    Ok(described)
}

pub(super) use super::routed::param_hints as value_hints;

/// The bind-once agreement (ADR-0079): the statement bound once, its parameters kept as
/// `Param` nodes typed by `hints`, has final types and the described columns.
fn bound_once(
    cat: &impl rizzdb_sql::CatalogLookup,
    stmt: &Parsed,
    hints: &[Option<DataType>],
    described: &[(String, DataType)],
) -> Result<(), String> {
    let parsed = stmt.with_param_count(hints.len());
    match rizzdb_sql::bind(&parsed, cat, hints) {
        Ok(rizzdb_sql::BoundStatement::Query(q)) if q.columns == described => Ok(()),
        Ok(rizzdb_sql::BoundStatement::Query(q)) => Err(format!(
            "bound once as {:?}, described as {described:?}",
            q.columns
        )),
        Ok(rizzdb_sql::BoundStatement::Other(kind)) => {
            Err(format!("bound once as a {kind:?}, not a query"))
        }
        Ok(other) => Err(format!("bound once as {other:?}, not a query")),
        Err(e) => Err(format!("binding once failed: {e}")),
    }
}

/// [`described`] for a statement that returns rows (`Ok(None)` otherwise, without describing).
pub(super) fn described_if_rows(
    reader: &impl Reader,
    stmt: &Parsed,
    params: &[Value],
) -> Result<Option<Vec<(String, DataType)>>, String> {
    if stmt.returns_rows() {
        described(reader, stmt, params)
    } else {
        Ok(None)
    }
}

/// Panics unless `result` agrees with `declared` (the statement's description).
pub(super) fn check(
    declared: &Result<Option<Vec<(String, DataType)>>, String>,
    stmt: &Parsed,
    sql: Option<&str>,
    result: &ResultSet,
) {
    let outcome = match declared {
        Ok(Some(cols)) => check_type_agreement(Some(cols), result),
        Ok(None) => Err(format!(
            "described as returning no rows, returned columns {:?}",
            result.columns()
        )),
        Err(e) => Err(format!("describe failed ({e}) for a statement that ran")),
    };
    if let Err(e) = outcome {
        disagree(&e, stmt, sql);
    }
}

fn disagree(e: &str, stmt: &Parsed, sql: Option<&str>) -> ! {
    match sql {
        Some(sql) => panic!("type/value agreement: {e}\nSQL: {sql}"),
        None => panic!("type/value agreement: {e}\nstatement: {stmt:?}"),
    }
}

/// The check of a streamed result, item by item.
// mem-bounded: O(schema) query result column metadata
pub(super) struct Stream<'a> {
    declared: &'a Result<Option<Vec<(String, DataType)>>, String>,
    stmt: &'a Parsed,
    columns: Option<Vec<(String, DataType)>>,
    rows: usize,
}

impl<'a> Stream<'a> {
    pub(super) fn new(
        declared: &'a Result<Option<Vec<(String, DataType)>>, String>,
        stmt: &'a Parsed,
    ) -> Self {
        Self {
            declared,
            stmt,
            columns: None,
            rows: 0,
        }
    }

    /// Panics unless `item` agrees with the description and the columns streamed before it.
    pub(super) fn item(&mut self, item: &StreamItem<'_>) {
        let outcome = match item {
            StreamItem::Columns(cols) => {
                self.columns = Some(cols.to_vec());
                match self.declared {
                    Ok(Some(d)) => check_declared_columns(d, cols),
                    Ok(None) => Err(format!("described as returning no rows, streamed {cols:?}")),
                    Err(e) => Err(format!("describe failed ({e}) for a statement that ran")),
                }
            }
            StreamItem::Batch(rb) => match &self.columns {
                Some(cols) => {
                    let r = check_batch_agreement(cols, rb, self.rows);
                    self.rows += rb.len();
                    r
                }
                None => Err("a batch streamed before its columns".to_owned()),
            },
        };
        if let Err(e) = outcome {
            disagree(&e, self.stmt, None);
        }
    }
}
