//! DDL and maintenance statements, as parsed: plain data the execution layer applies to the
//! catalog (ADR-0079 keeps the syntax tree of queries and writes inside this crate).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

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
    /// `DROP TABLE [IF EXISTS] name [CASCADE | RESTRICT]`.
    DropTable {
        /// The table.
        name: String,
        /// Whether a missing table is not an error.
        if_exists: bool,
        /// Whether dependent views/constraints should be dropped (`CASCADE`).
        cascade: bool,
    },
    /// `ALTER TABLE table <op>`.
    AlterTable {
        /// The table.
        table: String,
        /// The change.
        op: AlterTableOp,
    },
    /// `TRUNCATE [TABLE] table [RESTART IDENTITY | CONTINUE IDENTITY] [CASCADE | RESTRICT]`.
    Truncate {
        /// The table.
        table: String,
        /// Whether owned sequences should be restarted (`RESTART IDENTITY`).
        restart_identity: bool,
        /// Whether referencing tables should also be truncated (`CASCADE`).
        cascade: bool,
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
    /// `CREATE SCHEMA [IF NOT EXISTS] name`.
    CreateSchema {
        /// The schema name.
        name: String,
        /// Whether an existing schema is not an error.
        if_not_exists: bool,
    },
    /// `DROP SCHEMA [IF EXISTS] name [, ...] [CASCADE | RESTRICT]`.
    DropSchema {
        /// Schema names to drop, in statement order.
        names: Vec<String>,
        /// Whether missing schemas are silently ignored.
        if_exists: bool,
        /// Whether contained objects should be dropped (`CASCADE`).
        cascade: bool,
    },
    /// `CREATE SEQUENCE [IF NOT EXISTS] [schema.]name [options...]`.
    CreateSequence(CreateSequence),
    /// `ALTER SEQUENCE [IF EXISTS] [schema.]name [options...]`.
    AlterSequence(AlterSequence),
    /// `DROP SEQUENCE [IF EXISTS] [schema.]name [, ...] [CASCADE | RESTRICT]`.
    DropSequence {
        /// Sequence names to drop, in statement order.
        names: Vec<String>,
        /// Whether missing sequences are silently ignored.
        if_exists: bool,
        /// Whether `CASCADE` was specified.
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

/// Sequence parameters shared by `CREATE SEQUENCE`, `ALTER SEQUENCE`, and
/// `GENERATED ... AS IDENTITY (...)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SequenceOptions {
    /// Optional `AS smallint | integer | bigint`.
    pub data_type: Option<rizzdb_core::DataType>,
    /// Optional `INCREMENT [BY] n`.
    pub increment: Option<i64>,
    /// `Some(Some(v))` for `MINVALUE v`; `Some(None)` for `NO MINVALUE`.
    pub min_value: Option<Option<i64>>,
    /// `Some(Some(v))` for `MAXVALUE v`; `Some(None)` for `NO MAXVALUE`.
    pub max_value: Option<Option<i64>>,
    /// Optional `START [WITH] n`.
    pub start_value: Option<i64>,
    /// `ALTER SEQUENCE`: `Some(None)` for `RESTART`; `Some(Some(v))` for `RESTART [WITH] v`.
    pub restart: Option<Option<i64>>,
    /// Optional `CACHE n`.
    pub cache: Option<i64>,
    /// `Some(true)` for `CYCLE`; `Some(false)` for `NO CYCLE`.
    pub cycle: Option<bool>,
    /// `Some(None)` for `OWNED BY NONE`; `Some(Some((table, col)))` for `OWNED BY table.col`.
    pub owned_by: Option<Option<(String, String)>>,
}

/// `CREATE SEQUENCE`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateSequence {
    /// Sequence name (optionally schema-qualified).
    pub name: String,
    /// Whether `IF NOT EXISTS` was specified.
    pub if_not_exists: bool,
    /// Sequence options.
    pub options: SequenceOptions,
}

/// `ALTER SEQUENCE`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlterSequence {
    /// Sequence name (optionally schema-qualified).
    pub name: String,
    /// Whether `IF EXISTS` was specified.
    pub if_exists: bool,
    /// Sequence options to modify.
    pub options: SequenceOptions,
}

/// Implicit sequence specification attached to a `SERIAL`/`BIGSERIAL`/`SMALLSERIAL` or
/// `GENERATED {ALWAYS | BY DEFAULT} AS IDENTITY` column in `CREATE TABLE`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoSequenceCol {
    /// Column name.
    pub column: String,
    /// Backing integer type (`Int16`, `Int32`, or `Int64`).
    pub data_type: rizzdb_core::DataType,
    /// `None` for `SERIAL` families; `Some(Always | ByDefault)` for `IDENTITY` columns.
    pub identity: Option<rizzdb_core::IdentityKind>,
    /// Optional inline sequence options from `GENERATED ... AS IDENTITY (...)`.
    pub options: SequenceOptions,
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
    /// Implicit owned sequences declared via `SERIAL`/`BIGSERIAL`/`SMALLSERIAL` or
    /// `GENERATED ... AS IDENTITY`.
    pub auto_sequences: Vec<AutoSequenceCol>,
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
    /// `DROP [COLUMN] name [CASCADE | RESTRICT]`.
    DropColumn {
        /// The column.
        name: String,
        /// Whether dependent views/constraints should be dropped (`CASCADE`).
        cascade: bool,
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
