//! DDL and maintenance statements, as parsed: plain data the execution layer applies to the
//! catalog (ADR-0079 keeps the syntax tree of queries and writes inside this crate).

use rizzdb_core::{
    CheckConstraint, ColumnDef, ColumnTypeBound, ForeignKeyAction, TableStorage, Value,
};

/// A statement that changes or maintains the catalog rather than reading or writing rows.
#[derive(Clone, Debug, PartialEq)]
pub enum Utility {
    /// `CREATE TABLE`.
    CreateTable(CreateTable),
    /// `CREATE [UNIQUE | BITMAP | FULLTEXT] INDEX`.
    CreateIndex(CreateIndex),
    /// `DROP INDEX name`.
    DropIndex {
        /// The index.
        name: String,
    },
    /// `DROP TABLE [IF EXISTS] name`.
    DropTable {
        /// The table.
        name: String,
        /// Whether a missing table is not an error.
        if_exists: bool,
    },
    /// `ALTER TABLE table <op>`.
    AlterTable {
        /// The table.
        table: String,
        /// The change.
        op: AlterTableOp,
    },
    /// `TRUNCATE [TABLE] table`.
    Truncate {
        /// The table.
        table: String,
    },
    /// `CREATE [OR REPLACE] VIEW name [(cols)] AS <select>`.
    CreateView(CreateView),
    /// `DROP VIEW [IF EXISTS] name [, ...] [CASCADE | RESTRICT]`.
    DropView {
        /// View names to drop, in statement order.
        names: Vec<String>,
        /// Whether missing views are silently ignored.
        if_exists: bool,
        /// Whether dependent views should also be dropped (`CASCADE`).
        cascade: bool,
    },
    /// `CHECKPOINT`.
    Checkpoint,
    /// `COMPACT [TABLE] table`.
    CompactTable {
        /// The table.
        table: String,
    },
}

/// `CREATE [OR REPLACE] VIEW`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateView {
    /// The view name.
    pub name: String,
    /// Whether `OR REPLACE` was specified.
    pub or_replace: bool,
    /// Optional explicit output column names.
    pub columns: Option<Vec<String>>,
    /// The verbatim SQL `SELECT` definition after `AS`.
    pub query_sql: String,
}

/// `CREATE TABLE`.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateTable {
    /// The table.
    pub name: String,
    /// Whether an existing table is not an error.
    pub if_not_exists: bool,
    /// The columns, in order.
    pub columns: Vec<ColumnDef>,
    /// The primary key's column names.
    pub primary_key: Vec<String>,
    /// The storage layout, when given.
    pub storage: Option<TableStorage>,
    /// Each column's `DEFAULT` expression, as SQL text.
    pub default_exprs: Vec<(String, String)>,
    /// The `CHECK` constraints.
    pub checks: Vec<CheckConstraint>,
    /// The `UNIQUE` constraints: an optional name and the column names.
    pub unique_constraints: Vec<(Option<String>, Vec<String>)>,
    /// The `FOREIGN KEY` constraints.
    pub foreign_keys: Vec<ParsedForeignKey>,
    /// Length and precision bounds of the columns that declare them.
    pub type_bounds: Vec<(String, ColumnTypeBound)>,
}

/// `CREATE INDEX`.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateIndex {
    /// The index.
    pub name: String,
    /// Whether an existing index is not an error.
    pub if_not_exists: bool,
    /// The indexed table.
    pub table: String,
    /// The indexed column names, in order.
    pub columns: Vec<String>,
    /// Per column: whether it is descending.
    pub desc: Vec<bool>,
    /// Per column: the band bounds of a banded bitmap column.
    pub bands: Vec<Option<Vec<Value>>>,
    /// `UNIQUE`.
    pub unique: bool,
    /// `USING BITMAP`.
    pub bitmap: bool,
    /// `USING FULLTEXT`.
    pub fulltext: bool,
}

/// The change of an `ALTER TABLE`.
#[derive(Clone, Debug, PartialEq)]
pub enum AlterTableOp {
    /// `ADD [COLUMN] name type [NOT NULL] [DEFAULT literal]`.
    AddColumn {
        /// The new column.
        column: ColumnDef,
        /// Its value in the existing rows.
        default: Value,
        /// Its length or precision bound.
        type_bound: Option<ColumnTypeBound>,
    },
    /// `DROP [COLUMN] name`.
    DropColumn {
        /// The column.
        name: String,
    },
    /// `RENAME [COLUMN] old TO new`.
    RenameColumn {
        /// The current name.
        old_name: String,
        /// The new name.
        new_name: String,
    },
}

/// A `FOREIGN KEY` constraint of `CREATE TABLE`, by column names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedForeignKey {
    /// The constraint's name, when given.
    pub name: Option<String>,
    /// The referencing columns.
    pub columns: Vec<String>,
    /// The referenced table.
    pub parent_table: String,
    /// The referenced columns; `None` for the parent's primary key.
    pub parent_columns: Option<Vec<String>>,
    /// `ON DELETE`.
    pub on_delete: ForeignKeyAction,
    /// `ON UPDATE`.
    pub on_update: ForeignKeyAction,
}
