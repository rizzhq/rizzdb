//! Table schemas and rows.

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::ids::{ColumnId, IndexId, ProjectionId, TableId};
use crate::value::Value;

/// Column data types (ADR 0010).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DataType {
    /// 64-bit signed integer.
    Int64,
    /// 64-bit float, canonicalized.
    Float64,
    /// Boolean.
    Bool,
    /// UTF-8 text.
    Text,
    /// Normalized JSON.
    Json,
}

/// A column definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnDef {
    /// Column name, unique within the table.
    pub name: String,
    /// Column type.
    pub data_type: DataType,
    /// Whether the column accepts NULL.
    pub nullable: bool,
}

/// A table definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableDef {
    /// Table identifier.
    pub id: TableId,
    /// Table name.
    pub name: String,
    /// Column slots in order; a [`ColumnId`] indexes this list. The list is append-only
    /// (ADR 0020): a later definition of the table never removes or reorders a slot.
    pub columns: Vec<ColumnDef>,
    /// The single-column primary key: NOT NULL, of type `Int64`, `Text` or `Bool`.
    pub primary_key: ColumnId,
    /// How the table's authority stores its rows (Phase 13b, "Storage kind in the catalog"):
    /// chosen at creation and recorded in its `CreateTable` record, never changed.
    pub storage: TableStorage,
}

/// The storage kind of a table's authority (Phase 13b; ADR 0013, 0014). Recorded in the
/// table's `CreateTable` record (`kind_version` 2 for [`TableStorage::Lsm`]; a version 1 record
/// means [`TableStorage::Reference`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TableStorage {
    /// The reference authority (full-state files): every P0 and 13a table.
    #[default]
    Reference,
    /// The LSM row store (runs named in the manifest).
    Lsm,
    /// Phase 15: a column-primary table, an LSM table whose row-tree runs store their blocks
    /// column-wise (ADR 0015; catalog storage tag 3).
    Column,
}

impl TableStorage {
    /// Whether the table is an LSM table (row-primary or column-primary).
    pub fn is_lsm(self) -> bool {
        matches!(self, TableStorage::Lsm | TableStorage::Column)
    }
}

impl TableDef {
    /// Checks the definition's structural rules.
    pub fn validate(&self) -> Result<()> {
        let invalid = |message: &str| {
            Err(Error::InvalidSchema {
                message: message.to_owned(),
            })
        };
        if self.name.is_empty() {
            return invalid("empty table name");
        }
        if self.columns.is_empty() {
            return invalid("table has no columns");
        }
        if self.columns.len() > usize::from(u16::MAX) {
            return invalid("too many columns");
        }
        let mut names = BTreeSet::new();
        for column in &self.columns {
            if column.name.is_empty() {
                return invalid("empty column name");
            }
            if !names.insert(column.name.as_str()) {
                return invalid("duplicate column name");
            }
        }
        let Some(pk) = self.columns.get(self.primary_key.index()) else {
            return invalid("primary key column out of range");
        };
        if pk.nullable {
            return invalid("primary key column is nullable");
        }
        if !matches!(
            pk.data_type,
            DataType::Int64 | DataType::Text | DataType::Bool
        ) {
            return invalid("primary key column must be Int64, Text or Bool");
        }
        Ok(())
    }

    /// Checks a row's arity, types and nullability against this table.
    pub fn check_row(&self, row: &Row) -> Result<()> {
        if row.values().len() != self.columns.len() {
            return Err(Error::ArityMismatch {
                expected: self.columns.len(),
                actual: row.values().len(),
            });
        }
        for (i, (value, column)) in row.values().iter().zip(&self.columns).enumerate() {
            let column_id = ColumnId::new(u16::try_from(i).map_err(|_| Error::InvalidSchema {
                message: "too many columns".to_owned(),
            })?);
            match value.data_type() {
                None if !column.nullable => return Err(Error::NullViolation { column: column_id }),
                Some(t) if t != column.data_type => {
                    return Err(Error::TypeMismatch { column: column_id });
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Returns the primary key value of a row that passed [`TableDef::check_row`].
    ///
    /// # Panics
    ///
    /// Panics if the row is shorter than the primary key index.
    pub fn key_of<'a>(&self, row: &'a Row) -> &'a Value {
        &row.values()[self.primary_key.index()]
    }
}

/// A table definition without its identifier, which `create_table` assigns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableDefInput {
    /// Table name.
    pub name: String,
    /// Columns in order.
    pub columns: Vec<ColumnDef>,
    /// Primary key column.
    pub primary_key: ColumnId,
}

/// A column projection of a table (ADR 0007).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectionDef {
    /// Projection identifier.
    pub id: ProjectionId,
    /// Name, unique among projections.
    pub name: String,
    /// Projected table.
    pub table: TableId,
    /// Projected columns, non-empty and distinct.
    pub columns: Vec<ColumnId>,
}

impl ProjectionDef {
    /// Checks the projection against its table.
    pub fn validate(&self, table: &TableDef) -> Result<()> {
        let invalid = |message: &str| {
            Err(Error::InvalidSchema {
                message: message.to_owned(),
            })
        };
        if self.name.is_empty() {
            return invalid("empty projection name");
        }
        if self.columns.is_empty() {
            return invalid("projection has no columns");
        }
        let mut seen = BTreeSet::new();
        for c in &self.columns {
            if c.index() >= table.columns.len() {
                return invalid("projection column out of range");
            }
            if !seen.insert(*c) {
                return invalid("duplicate projection column");
            }
        }
        Ok(())
    }
}

/// A bitmap index on one column of a table (ADR 0008).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexDef {
    /// Index identifier.
    pub id: IndexId,
    /// Name, unique among indexes.
    pub name: String,
    /// Indexed table.
    pub table: TableId,
    /// Indexed column: `NOT NULL`, of type `Int64`, `Text` or `Bool`.
    pub column: ColumnId,
}

impl IndexDef {
    /// Checks the index against its table.
    pub fn validate(&self, table: &TableDef) -> Result<()> {
        let invalid = |message: &str| {
            Err(Error::InvalidSchema {
                message: message.to_owned(),
            })
        };
        if self.name.is_empty() {
            return invalid("empty index name");
        }
        let Some(col) = table.columns.get(self.column.index()) else {
            return invalid("index column out of range");
        };
        if col.nullable {
            return invalid("indexed column must be NOT NULL");
        }
        if !matches!(
            col.data_type,
            DataType::Int64 | DataType::Text | DataType::Bool
        ) {
            return invalid("indexed column must be Int64, Text or Bool");
        }
        Ok(())
    }
}

/// A row: values in table column order.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Row(Arc<[Value]>);

impl Row {
    /// Creates a row from values in column order.
    pub fn new(values: Vec<Value>) -> Self {
        Self(Arc::from(values))
    }

    /// Returns the values.
    pub fn values(&self) -> &[Value] {
        &self.0
    }

    /// Returns one column's value, if the column exists.
    pub fn get(&self, column: ColumnId) -> Option<&Value> {
        self.0.get(column.index())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, data_type: DataType, nullable: bool) -> ColumnDef {
        ColumnDef {
            name: name.to_owned(),
            data_type,
            nullable,
        }
    }

    fn items() -> TableDef {
        TableDef {
            id: TableId::ZERO,
            name: "items".to_owned(),
            columns: vec![
                col("id", DataType::Int64, false),
                col("category", DataType::Text, false),
                col("value", DataType::Float64, true),
            ],
            primary_key: ColumnId::ZERO,
            storage: Default::default(),
        }
    }

    fn schema_error(def: &TableDef) -> String {
        match def.validate() {
            Err(Error::InvalidSchema { message }) => message,
            other => panic!("expected InvalidSchema, got {other:?}"),
        }
    }

    #[test]
    fn valid_table() {
        assert_eq!(items().validate(), Ok(()));
        for data_type in [DataType::Text, DataType::Bool] {
            let mut d = items();
            d.columns[0].data_type = data_type;
            assert_eq!(d.validate(), Ok(()), "{data_type:?} primary key");
        }
    }

    #[test]
    fn validate_rules() {
        let mut d = items();
        d.name.clear();
        assert_eq!(schema_error(&d), "empty table name");

        let mut d = items();
        d.columns.clear();
        assert_eq!(schema_error(&d), "table has no columns");

        let mut d = items();
        d.columns[1].name.clear();
        assert_eq!(schema_error(&d), "empty column name");

        let mut d = items();
        d.columns[2].name = "id".to_owned();
        assert_eq!(schema_error(&d), "duplicate column name");

        let mut d = items();
        d.primary_key = ColumnId::new(3);
        assert_eq!(schema_error(&d), "primary key column out of range");

        let mut d = items();
        d.primary_key = ColumnId::new(2);
        assert_eq!(schema_error(&d), "primary key column is nullable");

        let mut d = items();
        d.columns[2].nullable = false;
        d.primary_key = ColumnId::new(2);
        assert_eq!(
            schema_error(&d),
            "primary key column must be Int64, Text or Bool"
        );

        let mut d = items();
        d.columns[1].data_type = DataType::Json;
        d.primary_key = ColumnId::new(1);
        assert_eq!(
            schema_error(&d),
            "primary key column must be Int64, Text or Bool"
        );

        let mut d = items();
        d.columns = (0..=u32::from(u16::MAX))
            .map(|i| col(&format!("c{i}"), DataType::Int64, false))
            .collect();
        assert_eq!(schema_error(&d), "too many columns");
    }

    #[test]
    fn check_row_rules() {
        let d = items();
        let ok = Row::new(vec![Value::Int64(1), Value::text("a"), Value::Null]);
        assert_eq!(d.check_row(&ok), Ok(()));
        assert_eq!(d.key_of(&ok), &Value::Int64(1));
        assert_eq!(
            d.check_row(&Row::new(vec![Value::Int64(1)])),
            Err(Error::ArityMismatch {
                expected: 3,
                actual: 1
            })
        );
        assert_eq!(
            d.check_row(&Row::new(vec![Value::Int64(1), Value::Null, Value::Null])),
            Err(Error::NullViolation {
                column: ColumnId::new(1)
            })
        );
        assert_eq!(
            d.check_row(&Row::new(vec![
                Value::Int64(1),
                Value::text("a"),
                Value::Int64(2)
            ])),
            Err(Error::TypeMismatch {
                column: ColumnId::new(2)
            })
        );
    }
}
