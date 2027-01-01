//! DDL and maintenance statements, as parsed: plain data the execution layer applies to the
//! catalog (ADR-0079 keeps the syntax tree of queries and writes inside this crate).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use rizzdb_core::{ColumnTypeBound, ForeignKeyAction, ParsedObjectName, TableStorage, Value};

/// A parsed `CHECK (...)` constraint before catalog/column binding into [`rizzdb_core::CheckConstraint`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedCheckConstraint {
    /// Optional explicit constraint name (`CONSTRAINT name CHECK (...)`).
    pub name: Option<String>,
    /// Verbatim SQL boolean expression inside `CHECK (...)`.
    pub expr_sql: String,
    /// `true` when validated (default); `false` for `NOT VALID`.
    pub validated: bool,
}

impl ParsedCheckConstraint {
    /// Creates a validated parsed `CHECK` constraint.
    #[must_use]
    pub fn new(name: Option<String>, expr_sql: String) -> Self {
        Self {
            name,
            expr_sql,
            validated: true,
        }
    }
}

/// A statement that changes or maintains the catalog rather than reading or writing rows.
#[derive(Clone, Debug, PartialEq)]
pub enum Utility {
    /// `CREATE TABLE`.
    CreateTable(CreateTable),
    /// `CREATE TABLE [IF NOT EXISTS] name [(cols)] [WITH (...)] AS <select> [WITH [NO] DATA]`.
    CreateTableAs(CreateTableAs),
    /// `CREATE [UNIQUE | BITMAP | FULLTEXT] INDEX`.
    CreateIndex(CreateIndex),
    /// `DROP INDEX [IF EXISTS] [schema.]name [CASCADE | RESTRICT]`.
    DropIndex {
        /// The index name (optionally schema-qualified).
        name: ParsedObjectName,
        /// Whether a missing index is not an error.
        if_exists: bool,
        /// Whether dependent foreign key constraints should be dropped (`CASCADE`).
        cascade: bool,
    },
    /// `DROP TABLE [IF EXISTS] name [CASCADE | RESTRICT]`.
    DropTable {
        /// The table.
        name: ParsedObjectName,
        /// Whether a missing table is not an error.
        if_exists: bool,
        /// Whether dependent views/constraints should be dropped (`CASCADE`).
        cascade: bool,
    },
    /// `ALTER TABLE [IF EXISTS] table <op1> [, <op2>, ...]`.
    AlterTable {
        /// The table.
        table: ParsedObjectName,
        /// Whether a missing table is not an error.
        if_exists: bool,
        /// The ordered list of alterations to apply atomically.
        ops: Vec<AlterTableOp>,
    },
    /// `TRUNCATE [TABLE] [ONLY] table [, ...] [RESTART IDENTITY | CONTINUE IDENTITY] [CASCADE | RESTRICT]`.
    Truncate {
        /// Tables to truncate, in statement order.
        tables: Vec<ParsedObjectName>,
        /// Whether owned sequences should be restarted (`RESTART IDENTITY`).
        restart_identity: bool,
        /// Whether referencing tables should also be truncated (`CASCADE`).
        cascade: bool,
    },
    /// `COMMENT ON <object> IS { 'text' | NULL }` (`docs/internals/mvcc-and-transactions.md`).
    CommentOn {
        /// Target object clause.
        target: CommentObject,
        /// Comment text, or `None` for `IS NULL`.
        comment: Option<String>,
    },
    /// `CREATE [OR REPLACE] VIEW name [(cols)] AS <select>`.
    CreateView(CreateView),
    /// `DROP VIEW [IF EXISTS] name [, ...] [CASCADE | RESTRICT]`.
    DropView {
        /// View names to drop, in statement order.
        names: Vec<ParsedObjectName>,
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
        names: Vec<ParsedObjectName>,
        /// Whether missing sequences are silently ignored.
        if_exists: bool,
        /// Whether `CASCADE` was specified.
        cascade: bool,
    },
    /// `CREATE TYPE [schema.]name AS ENUM ('a', 'b', ...)` (`docs/internals/sql-and-types.md`).
    CreateTypeEnum {
        /// Type name (optionally schema-qualified).
        name: ParsedObjectName,
        /// Ordered enum label strings (may be empty).
        labels: Vec<String>,
    },
    /// `ALTER TYPE [schema.]name <op>` (`docs/internals/sql-and-types.md`).
    AlterType {
        /// Type name (optionally schema-qualified).
        name: ParsedObjectName,
        /// Alteration operation.
        op: AlterTypeOp,
    },
    /// `DROP TYPE [IF EXISTS] [schema.]name [, ...] [CASCADE | RESTRICT]` (`docs/internals/sql-and-types.md`).
    DropType {
        /// Type names to drop, in statement order.
        names: Vec<ParsedObjectName>,
        /// Whether missing types are silently ignored.
        if_exists: bool,
        /// Whether dependent views/columns should be dropped (`CASCADE`).
        cascade: bool,
    },
    /// `CHECKPOINT`.
    Checkpoint,
    /// `COMPACT [TABLE] table`.
    CompactTable {
        /// The table.
        table: ParsedObjectName,
    },
    /// `ANALYZE [VERBOSE] [table [(col, ...)] [, ...]]` (`docs/internals/query-execution.md`).
    Analyze {
        /// Target `(table, optional_columns)` list; empty analyzes all tables.
        targets: Vec<(ParsedObjectName, Vec<String>)>,
    },
}

/// A parsed SQL type reference before catalog resolution (`docs/internals/sql-and-types.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SqlTypeName {
    /// A built-in [`rizzdb_core::DataType`].
    Builtin(rizzdb_core::DataType),
    /// A user-defined type name (possibly schema-qualified, e.g. `status` or `app.status`),
    /// optionally with array brackets (`is_array`).
    UserDefined {
        /// Type name as parsed.
        name: ParsedObjectName,
        /// Whether `[]` / `ARRAY` suffix was present.
        is_array: bool,
    },
}

impl SqlTypeName {
    /// Returns the built-in [`rizzdb_core::DataType`] if this is [`Self::Builtin`].
    #[must_use]
    pub fn as_builtin(&self) -> Option<rizzdb_core::DataType> {
        match self {
            Self::Builtin(dt) => Some(*dt),
            Self::UserDefined { .. } => None,
        }
    }
}

/// A parsed column definition in `CREATE TABLE` or `ALTER TABLE ADD COLUMN` before user-defined
/// type resolution (`docs/internals/sql-and-types.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedColumnDef {
    /// Column name.
    pub name: String,
    /// Parsed SQL type (built-in or user-defined).
    pub data_type: SqlTypeName,
    /// Whether `NULL` is allowed.
    pub nullable: bool,
}

/// Operations supported by `ALTER TYPE` (`docs/internals/sql-and-types.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AlterTypeOp {
    /// `ADD VALUE [IF NOT EXISTS] 'label' [{BEFORE | AFTER} 'anchor']`.
    AddValue {
        /// New enum label string.
        label: String,
        /// Whether `IF NOT EXISTS` was specified.
        if_not_exists: bool,
        /// Insertion position relative to existing labels.
        placement: rizzdb_core::EnumPlacement,
    },
    /// `RENAME VALUE 'old' TO 'new'`.
    RenameValue {
        /// Existing label name.
        old_label: String,
        /// Replacement label name.
        new_label: String,
    },
    /// `RENAME TO new_name`.
    RenameTo {
        /// New unqualified type name within the same schema.
        new_name: String,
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
    /// `Some(None)` for `OWNED BY NONE`; `Some(Some((table, col)))` for `OWNED BY [schema.]table.col`.
    pub owned_by: Option<Option<(ParsedObjectName, String)>>,
}

/// `CREATE SEQUENCE`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateSequence {
    /// Sequence name (optionally schema-qualified).
    pub name: ParsedObjectName,
    /// Whether `IF NOT EXISTS` was specified.
    pub if_not_exists: bool,
    /// Sequence options.
    pub options: SequenceOptions,
}

/// `ALTER SEQUENCE`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlterSequence {
    /// Sequence name (optionally schema-qualified).
    pub name: ParsedObjectName,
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
    pub name: ParsedObjectName,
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
    pub name: ParsedObjectName,
    /// Whether an existing table is not an error.
    pub if_not_exists: bool,
    /// The columns, in order.
    pub columns: Vec<ParsedColumnDef>,
    /// The primary key's column names.
    pub primary_key: Vec<String>,
    /// Optional explicit `CONSTRAINT <name> PRIMARY KEY` name.
    pub primary_key_name: Option<String>,
    /// The storage layout, when given.
    pub storage: Option<TableStorage>,
    /// Each column's `DEFAULT` expression, as SQL text.
    pub default_exprs: Vec<(String, String)>,
    /// The `CHECK` constraints.
    pub checks: Vec<ParsedCheckConstraint>,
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

/// One key element of a parsed `CREATE INDEX` statement (`docs/internals/indexes-and-segments.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParsedIndexKey {
    /// Plain column identifier (including normalized `(col)`).
    Column(String),
    /// Raw SQL expression text (function call or parenthesized expression).
    Expr(String),
}

impl ParsedIndexKey {
    /// Returns the column name if this key is a plain column reference.
    #[must_use]
    pub fn as_column(&self) -> Option<&str> {
        match self {
            Self::Column(name) => Some(name.as_str()),
            Self::Expr(_) => None,
        }
    }
}

/// `CREATE INDEX`.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateIndex {
    /// The index.
    pub name: String,
    /// Whether an existing index is not an error.
    pub if_not_exists: bool,
    /// The indexed table.
    pub table: ParsedObjectName,
    /// The indexed key elements (plain columns or SQL expressions), in order.
    pub keys: Vec<ParsedIndexKey>,
    /// Per key: whether it is descending.
    pub desc: Vec<bool>,
    /// Per column: the band bounds of a banded bitmap column.
    pub bands: Vec<Option<Vec<Value>>>,
    /// Optional partial-index `WHERE` predicate SQL text (`docs/internals/indexes-and-segments.md`).
    pub predicate: Option<String>,
    /// `UNIQUE`.
    pub unique: bool,
    /// `USING BITMAP`.
    pub bitmap: bool,
    /// `USING FULLTEXT`.
    pub fulltext: bool,
}

impl CreateIndex {
    /// Returns all key names if every key is a plain column reference.
    #[must_use]
    pub fn plain_columns(&self) -> Option<Vec<String>> {
        self.keys
            .iter()
            .map(|k| k.as_column().map(ToOwned::to_owned))
            .collect()
    }
}

/// `CREATE TABLE [IF NOT EXISTS] name [(cols)] [WITH (...)] AS <select> [WITH [NO] DATA]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateTableAs {
    /// The target table name (optionally schema-qualified).
    pub name: ParsedObjectName,
    /// Whether `IF NOT EXISTS` was specified.
    pub if_not_exists: bool,
    /// Optional explicit output column names.
    pub columns: Vec<String>,
    /// The storage layout, when given.
    pub storage: Option<TableStorage>,
    /// The verbatim SQL `SELECT` / `WITH` / `VALUES` query after `AS`.
    pub query_sql: String,
    /// `true` for `WITH DATA` (default); `false` for `WITH NO DATA`.
    pub with_data: bool,
}

/// Column specification for `ALTER TABLE ... ADD [COLUMN] [IF NOT EXISTS] ...`.
#[derive(Clone, Debug, PartialEq)]
pub struct AlterAddColumn {
    /// Whether `IF NOT EXISTS` was specified.
    pub if_not_exists: bool,
    /// The new column definition.
    pub column: ParsedColumnDef,
    /// Optional `DEFAULT <expr>` SQL text (evaluated to backfill existing rows and persisted).
    pub default_expr: Option<String>,
    /// Its length or precision bound.
    pub type_bound: Option<ColumnTypeBound>,
    /// Optional implicit sequence for `SERIAL`/`BIGSERIAL`/`SMALLSERIAL` or `GENERATED AS IDENTITY`.
    pub auto_sequence: Option<AutoSequenceCol>,
    /// Inline `PRIMARY KEY` constraint on the added column, if any.
    pub inline_primary_key: bool,
    /// Inline `UNIQUE` constraints on the added column (optional constraint name).
    pub inline_uniques: Vec<Option<String>>,
    /// Inline `CHECK` constraints on the added column.
    pub inline_checks: Vec<ParsedCheckConstraint>,
    /// Inline `REFERENCES` foreign key constraints on the added column.
    pub inline_foreign_keys: Vec<ParsedForeignKey>,
}

/// One alteration action of an `ALTER TABLE`.
#[derive(Clone, Debug, PartialEq)]
pub enum AlterTableOp {
    /// `ADD [COLUMN] [IF NOT EXISTS] name type [NOT NULL] [DEFAULT expr] [...]`.
    AddColumn(Box<AlterAddColumn>),
    /// `DROP [COLUMN] [IF EXISTS] name [CASCADE | RESTRICT]`.
    DropColumn {
        /// Whether `IF EXISTS` was specified.
        if_exists: bool,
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
    /// `RENAME TO new_name`.
    RenameTable {
        /// The new unqualified table name (within the table's current schema).
        new_name: String,
    },
    /// `RENAME CONSTRAINT old TO new`.
    RenameConstraint {
        /// The current constraint name.
        old_name: String,
        /// The new constraint name.
        new_name: String,
    },
    /// `ALTER [COLUMN] name SET NOT NULL`.
    AlterColumnSetNotNull {
        /// The column name.
        name: String,
    },
    /// `ALTER [COLUMN] name DROP NOT NULL`.
    AlterColumnDropNotNull {
        /// The column name.
        name: String,
    },
    /// `ALTER [COLUMN] name SET DEFAULT expr`.
    AlterColumnSetDefault {
        /// The column name.
        name: String,
        /// Verbatim SQL expression for the new default.
        expr: String,
    },
    /// `ALTER [COLUMN] name DROP DEFAULT`.
    AlterColumnDropDefault {
        /// The column name.
        name: String,
    },
    /// `ALTER [COLUMN] name [SET DATA] TYPE data_type [USING expr]`.
    AlterColumnType {
        /// The column name.
        name: String,
        /// Target column data type.
        data_type: SqlTypeName,
        /// Target length/precision bound, if any.
        type_bound: Option<ColumnTypeBound>,
        /// Optional `USING <expr>` SQL text evaluated against the old row.
        using_expr: Option<String>,
    },
    /// `ADD [CONSTRAINT name] CHECK (expr) [NOT VALID]`.
    AddCheck {
        /// The check constraint (carries `validated`).
        check: ParsedCheckConstraint,
    },
    /// `ADD [CONSTRAINT name] UNIQUE (cols...)`.
    AddUnique {
        /// Optional constraint name.
        name: Option<String>,
        /// Constrained column names.
        columns: Vec<String>,
    },
    /// `ADD [CONSTRAINT name] PRIMARY KEY (cols...)`.
    AddPrimaryKey {
        /// Optional constraint name.
        name: Option<String>,
        /// Primary key column names.
        columns: Vec<String>,
    },
    /// `ADD [CONSTRAINT name] FOREIGN KEY (cols...) REFERENCES ... [NOT VALID]`.
    AddForeignKey {
        /// Parsed foreign key specification.
        fk: ParsedForeignKey,
        /// `true` unless `NOT VALID` was specified.
        validated: bool,
    },
    /// `DROP CONSTRAINT [IF EXISTS] name [CASCADE | RESTRICT]`.
    DropConstraint {
        /// Whether `IF EXISTS` was specified.
        if_exists: bool,
        /// The constraint name.
        name: String,
        /// Whether dependent constraints/objects should be dropped (`CASCADE`).
        cascade: bool,
    },
    /// `VALIDATE CONSTRAINT name`.
    ValidateConstraint {
        /// The constraint name to validate.
        name: String,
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
    pub parent_table: ParsedObjectName,
    /// The referenced columns; `None` for the parent's primary key.
    pub parent_columns: Option<Vec<String>>,
    /// `ON DELETE`.
    pub on_delete: ForeignKeyAction,
    /// `ON UPDATE`.
    pub on_update: ForeignKeyAction,
}

/// Target clause of a `COMMENT ON ... IS { 'text' | NULL }` statement (`docs/internals/mvcc-and-transactions.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommentObject {
    /// `COMMENT ON TABLE [schema.]name`.
    Table(ParsedObjectName),
    /// `COMMENT ON COLUMN [schema.]relation.column`.
    Column {
        /// Table or view name (optionally schema-qualified).
        relation: ParsedObjectName,
        /// Column name.
        column: String,
    },
    /// `COMMENT ON INDEX [schema.]name`.
    Index(ParsedObjectName),
    /// `COMMENT ON VIEW [schema.]name`.
    View(ParsedObjectName),
    /// `COMMENT ON SCHEMA name`.
    Schema(String),
    /// `COMMENT ON TYPE [schema.]name`.
    Type(ParsedObjectName),
    /// `COMMENT ON CONSTRAINT name ON [schema.]table`.
    Constraint {
        /// Table name (optionally schema-qualified).
        table: ParsedObjectName,
        /// Constraint name.
        name: String,
    },
}
