//! The type and value agreement oracle (feature `testing`; target architecture section 7):
//! every statement that returns rows is described on the same snapshot and its result checked
//! against the description (`rizzdb_core::result::check_type_agreement`). A disagreement
//! panics, naming the statement: a description that differs from the rows, or a value its
//! column's type does not admit, is a defect wherever a test meets it.

use std::fmt;

use rizzdb_core::result::{
    ResultSet, TypeAgreementError, check_batch_agreement, check_declared_columns,
    check_type_agreement,
};
use rizzdb_core::{DataType, Error, Value};

use rizzdb_sql::{Parsed, StatementKind};

use super::{StreamItem, describe, pg_catalog};
use crate::reader::{Reader, ReaderCatalog};

/// Typed disagreement produced by the type/value agreement oracle (`docs/internals/crates-and-errors.md`).
#[derive(Debug)]
pub(super) enum AgreementError {
    Describe(Error),
    BindOnceColumns {
        bound: Vec<(String, DataType)>,
        described: Vec<(String, DataType)>,
    },
    BindOnceNotQuery(String),
    BindOnceFailed(Error),
    NoRowsDescribed {
        streamed: bool,
        columns: Vec<(String, DataType)>,
    },
    BatchBeforeColumns,
    Type(Box<TypeAgreementError>),
}

impl From<Box<TypeAgreementError>> for AgreementError {
    fn from(err: Box<TypeAgreementError>) -> Self {
        Self::Type(err)
    }
}

impl fmt::Display for AgreementError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Describe(e) => write!(f, "describe failed ({e}) for a statement that ran"),
            Self::BindOnceColumns { bound, described } => {
                write!(f, "bound once as {bound:?}, described as {described:?}")
            }
            Self::BindOnceNotQuery(what) => write!(f, "bound once as {what}, not a query"),
            Self::BindOnceFailed(e) => write!(f, "binding once failed: {e}"),
            Self::NoRowsDescribed { streamed, columns } => {
                let verb = if *streamed {
                    "streamed"
                } else {
                    "returned columns"
                };
                write!(f, "described as returning no rows, {verb} {columns:?}")
            }
            Self::BatchBeforeColumns => f.write_str("a batch streamed before its columns"),
            Self::Type(e) => fmt::Display::fmt(e, f),
        }
    }
}

/// The statement's described output columns on `reader` as execution binds it: with its
/// parameters typed by their values (text and NULL untyped). `Err` is a failed
/// describe's error.
pub(super) fn described(
    reader: &impl Reader,
    stmt: &Parsed,
    params: &[Value],
    declared: &[Option<DataType>],
) -> Result<Option<Vec<(String, DataType)>>, AgreementError> {
    let cat = pg_catalog::CatalogReader::new(reader);
    let hints = super::routed::effective_param_hints(params, declared);
    let described = describe::describe(
        &ReaderCatalog(&cat),
        &stmt.with_param_count(hints.len()),
        &hints,
    )
    .map(|d| d.columns)
    .map_err(AgreementError::Describe)?;
    if let (StatementKind::Query, Some(cols)) = (stmt.kind(), &described) {
        bound_once(&ReaderCatalog(&cat), stmt, &hints, cols)?;
    }
    Ok(described)
}

/// The bind-once agreement (ADR-0079): the statement bound once, its parameters kept as
/// `Param` nodes typed by `hints`, has final types and the described columns.
fn bound_once(
    cat: &impl rizzdb_sql::CatalogLookup,
    stmt: &Parsed,
    hints: &[Option<DataType>],
    described: &[(String, DataType)],
) -> Result<(), AgreementError> {
    let parsed = stmt.with_param_count(hints.len());
    match rizzdb_sql::bind(&parsed, cat, hints) {
        Ok(rizzdb_sql::BoundStatement::Query(q)) if q.columns == described => Ok(()),
        Ok(rizzdb_sql::BoundStatement::Query(q)) => Err(AgreementError::BindOnceColumns {
            bound: q.columns,
            described: described.to_vec(),
        }),
        Ok(rizzdb_sql::BoundStatement::Other(kind)) => {
            Err(AgreementError::BindOnceNotQuery(format!("a {kind:?}")))
        }
        Ok(other) => Err(AgreementError::BindOnceNotQuery(format!("{other:?}"))),
        Err(e) => Err(AgreementError::BindOnceFailed(e)),
    }
}

/// [`described`] for a statement that returns rows (`Ok(None)` otherwise, without describing).
pub(super) fn described_if_rows(
    reader: &impl Reader,
    stmt: &Parsed,
    params: &[Value],
    declared: &[Option<DataType>],
) -> Result<Option<Vec<(String, DataType)>>, AgreementError> {
    if stmt.returns_rows() {
        described(reader, stmt, params, declared)
    } else {
        Ok(None)
    }
}

/// Panics unless `result` agrees with `declared` (the statement's description).
pub(super) fn check(
    declared: &Result<Option<Vec<(String, DataType)>>, AgreementError>,
    stmt: &Parsed,
    sql: Option<&str>,
    result: &ResultSet,
) {
    let outcome: Result<(), AgreementError> = match declared {
        Ok(Some(cols)) => check_type_agreement(Some(cols), result).map_err(AgreementError::from),
        Ok(None) => Err(AgreementError::NoRowsDescribed {
            streamed: false,
            columns: result.columns().to_vec(),
        }),
        Err(e) => {
            disagree(e, stmt, sql);
        }
    };
    if let Err(e) = outcome {
        disagree(&e, stmt, sql);
    }
}

fn disagree(e: &impl fmt::Display, stmt: &Parsed, sql: Option<&str>) -> ! {
    match sql {
        Some(sql) => panic!("type/value agreement: {e}\nSQL: {sql}"),
        None => panic!("type/value agreement: {e}\nstatement: {stmt:?}"),
    }
}

/// The check of a streamed result, item by item.
pub(super) struct Stream<'a> {
    declared: &'a Result<Option<Vec<(String, DataType)>>, AgreementError>,
    stmt: &'a Parsed,
    columns: Option<Vec<(String, DataType)>>,
    rows: usize,
}

impl<'a> Stream<'a> {
    pub(super) fn new(
        declared: &'a Result<Option<Vec<(String, DataType)>>, AgreementError>,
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
        let outcome: Result<(), AgreementError> = match item {
            StreamItem::Columns(cols) => {
                self.columns = Some(cols.to_vec());
                match self.declared {
                    Ok(Some(d)) => check_declared_columns(d, cols).map_err(AgreementError::from),
                    Ok(None) => Err(AgreementError::NoRowsDescribed {
                        streamed: true,
                        columns: cols.to_vec(),
                    }),
                    Err(e) => {
                        disagree(e, self.stmt, None);
                    }
                }
            }
            StreamItem::Batch(rb) => match &self.columns {
                Some(cols) => {
                    let r = check_batch_agreement(cols, rb, self.rows);
                    self.rows += rb.len();
                    r.map_err(AgreementError::from)
                }
                None => Err(AgreementError::BatchBeforeColumns),
            },
        };
        if let Err(e) = outcome {
            disagree(&e, self.stmt, None);
        }
    }
}
