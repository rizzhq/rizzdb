//! Expressions over at most one table row: constants (`DEFAULT`, `VALUES`, `LIMIT`), `CHECK`,
//! `UPDATE SET`, `RETURNING`, and `ON CONFLICT` over the existing and the `EXCLUDED` row. Each
//! binds through the SQL binder against a scope of the row's live columns, by the binder's own
//! name rule, and is coerced by [`TypeCoercer`] (ADR-0062), so it follows the typing and naming
//! rules of `SELECT`. The clause restrictions (no column outside the row, no aggregate, no
//! subquery, parameters only where allowed) are checked here, once, for every DML clause.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use rizzdb_core::{ColumnDef, ColumnId, DataType, Error, Result, TableDef};

use crate::coercion::TypeCoercer;
use crate::grouping::contains_agg;
use crate::ir::{BindMode, BindScope, EmptyCatalog, ScopeId, SqlBinder, TypedExpr};
use crate::parser::{SelectItem, SqlExpr};

/// The rows an expression may read.
#[derive(Clone, Copy)]
pub enum RowScope<'a> {
    /// No row: a column reference is an error.
    Constant,
    /// One row of the table, optionally qualified by its name.
    Table(&'a TableDef),
    /// One row of the table under an explicit alias (hiding the bare table name).
    TableWithAlias(&'a TableDef, &'a str),
    /// The live columns of a table being created, in order (the `CHECK` constraints of
    /// `CREATE TABLE`).
    Columns {
        /// The table's structured name.
        table: &'a rizzdb_core::ObjectName,
        /// Its columns.
        columns: &'a [ColumnDef],
    },
    /// The existing row of the table and the proposed row, qualified `EXCLUDED`.
    Conflict(&'a TableDef),
}

/// The clause an expression appears in, for the restriction errors.
#[derive(Clone, Copy)]
pub struct RowClause<'a> {
    /// Where the expression is, as the errors name it ("in RETURNING"; "here").
    pub place: &'a str,
    /// Whether positional parameters are allowed.
    pub params: bool,
    /// Whether scalar/`EXISTS`/`IN`/`ARRAY` subqueries are allowed.
    pub subqueries: bool,
}

impl RowClause<'static> {
    /// A clause whose errors say "here" and that allows parameters.
    pub const ANY: Self = Self {
        place: "here",
        params: true,
        subqueries: false,
    };
}

/// A bound, coerced row expression and the row columns it reads, in slot order: slot `i` of
/// the expression reads `inputs[i]` (`true` for the `EXCLUDED` row).
#[derive(Clone, Debug)]
pub struct BoundRowExpr {
    /// The expression; its depth-0 columns are slots into [`Self::inputs`].
    pub expr: TypedExpr,
    /// The columns read, by slot.
    pub inputs: Vec<(bool, ColumnId)>,
}

impl BoundRowExpr {
    /// Binds `expr` against `scope`, enforcing `clause`'s restrictions (see [`RowBinder`]).
    ///
    /// # Errors
    ///
    /// As [`RowBinder::bind`].
    pub(crate) fn bind(expr: &SqlExpr, scope: RowScope<'_>, clause: RowClause<'_>) -> Result<Self> {
        RowBinder::new(scope)?.bind(expr, clause)
    }

    /// Parses the SQL expression `sql` (a stored `DEFAULT` or `CHECK`) and binds it against
    /// `scope`, enforcing `clause`'s restrictions (see [`RowBinder::bind_sql`]).
    ///
    /// # Errors
    ///
    /// A parse error, or as [`RowBinder::bind_sql`].
    pub fn bind_sql(sql: &str, scope: RowScope<'_>, clause: RowClause<'_>) -> Result<Self> {
        Self::bind(&crate::parser::parse_sql_expr(sql)?, scope, clause)
    }

    /// Parses and binds `sql` against `scope` with `catalog` available (e.g. for user-defined
    /// `ENUM` casts in `DEFAULT`, `CHECK`, or `ALTER COLUMN ... USING`).
    ///
    /// # Errors
    ///
    /// A parse error, or as [`RowBinder::bind_sql_with_catalog`].
    pub fn bind_sql_with_catalog<C: crate::CatalogLookup>(
        catalog: &C,
        sql: &str,
        scope: RowScope<'_>,
        clause: RowClause<'_>,
    ) -> Result<Self> {
        RowBinder::new(scope)?.bind_sql_with_catalog(catalog, sql, clause)
    }

    /// Whether the expression reads column `id` of the target (not the `EXCLUDED`) row.
    #[must_use]
    pub fn reads(&self, id: ColumnId) -> bool {
        self.inputs.contains(&(false, id))
    }
}

/// The binder scope of one row, built once and reused for every expression of a statement.
pub struct RowBinder<'a> {
    scope: RowScope<'a>,
    bind_scope: core::cell::RefCell<BindScope>,
    /// The column id of each target slot (the `EXCLUDED` slots follow, in the same order).
    ids: Vec<ColumnId>,
}

impl<'a> RowBinder<'a> {
    /// The scope of `scope`'s row: its live columns, qualified by the table's name, then (for
    /// `ON CONFLICT`) the `EXCLUDED` row, reachable only qualified.
    ///
    /// # Errors
    ///
    /// `InvalidQuery` past the column limit.
    pub fn new(scope: RowScope<'a>) -> Result<Self> {
        let (bind_scope, ids) = match scope {
            RowScope::Constant => (BindScope::new(ScopeId(0)), Vec::new()),
            RowScope::Table(def) => {
                let mut s = BindScope::from_table_def(ScopeId(0), def.name.name().to_owned(), def);
                let n = s.entries.len();
                s.stamp_schema(0..n, def.name.schema());
                (s, def.live_columns().map(|(id, _)| id).collect())
            }
            RowScope::TableWithAlias(def, alias) => (
                BindScope::from_table_def(ScopeId(0), alias.to_owned(), def),
                def.live_columns().map(|(id, _)| id).collect(),
            ),
            RowScope::Conflict(def) => {
                let mut s = BindScope::from_table_def(ScopeId(0), def.name.name().to_owned(), def);
                let n = s.entries.len();
                s.stamp_schema(0..n, def.name.schema());
                // As a `NATURAL` right side, every `EXCLUDED` column shares its name with a
                // target column and is reachable only qualified.
                s.push_join(
                    Some("excluded".to_owned()),
                    def.live_columns()
                        .map(|(_, c)| (c.name.clone(), c.data_type))
                        .collect(),
                    true,
                    &[],
                )?;
                (s, def.live_columns().map(|(id, _)| id).collect())
            }
            RowScope::Columns { table, columns } => {
                let mut s = BindScope::new(ScopeId(0));
                let slots = s.push_item(
                    Some(table.name().to_owned()),
                    columns
                        .iter()
                        .map(|c| (c.name.clone(), c.data_type))
                        .collect(),
                )?;
                s.stamp_schema(slots, table.schema());
                let ids = (0..columns.len())
                    .map(|i| {
                        u16::try_from(i)
                            .map(ColumnId::new)
                            .map_err(|_| Error::InvalidSchema {
                                kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                                message: format!(
                                    "table {:?} has too many columns",
                                    table.display_sql()
                                ),
                            })
                    })
                    .collect::<Result<_>>()?;
                (s, ids)
            }
        };
        Ok(Self {
            scope,
            bind_scope: core::cell::RefCell::new(bind_scope),
            ids,
        })
    }

    /// Binds `expr`, enforcing `clause`'s restrictions.
    ///
    /// # Errors
    ///
    /// `InvalidQuery` for a column reference outside the scope, a qualifier other than the
    /// table's (or `EXCLUDED`), an aggregate, a subquery, or a parameter where none is allowed;
    /// `UnknownColumnName` for a name the row lacks; any binding error.
    pub(crate) fn bind(&self, expr: &SqlExpr, clause: RowClause<'_>) -> Result<BoundRowExpr> {
        self.bind_inferring(expr, clause, &mut [])
    }

    /// Parses the SQL expression `sql` and binds it, enforcing `clause`'s restrictions.
    ///
    /// # Errors
    ///
    /// A parse error; `InvalidQuery` for a column reference outside the scope, a qualifier
    /// other than the table's (or `EXCLUDED`), an aggregate, a subquery, or a parameter where
    /// none is allowed; `UnknownColumnName` for a name the row lacks; any binding error.
    pub fn bind_sql(&self, sql: &str, clause: RowClause<'_>) -> Result<BoundRowExpr> {
        self.bind(&crate::parser::parse_sql_expr(sql)?, clause)
    }

    /// Parses the SQL expression `sql` and binds it with `catalog` available (e.g. for user-defined
    /// enum casts in `DEFAULT` or `CHECK` expressions), enforcing `clause`'s restrictions.
    ///
    /// # Errors
    ///
    /// As [`Self::bind_sql`].
    pub fn bind_sql_with_catalog<C: crate::CatalogLookup>(
        &self,
        catalog: &C,
        sql: &str,
        clause: RowClause<'_>,
    ) -> Result<BoundRowExpr> {
        self.bind_inferring_with_catalog(
            catalog,
            &crate::parser::parse_sql_expr(sql)?,
            clause,
            &mut [],
        )
    }

    /// [`Self::bind`], inferring the types of the positional parameters in `params`.
    pub(crate) fn bind_inferring(
        &self,
        expr: &SqlExpr,
        clause: RowClause<'_>,
        params: &mut [Option<DataType>],
    ) -> Result<BoundRowExpr> {
        self.bind_inferring_with_catalog(&EmptyCatalog, expr, clause, params)
    }

    /// [`Self::bind_inferring`] with `catalog` available to bind subqueries when
    /// `clause.subqueries` is true.
    pub(crate) fn bind_inferring_with_catalog<C: crate::CatalogLookup>(
        &self,
        catalog: &C,
        expr: &SqlExpr,
        clause: RowClause<'_>,
        params: &mut [Option<DataType>],
    ) -> Result<BoundRowExpr> {
        check_restrictions(expr, self.scope, clause)?;
        if contains_agg(expr) {
            return Err(not_allowed("aggregate functions are", clause));
        }
        let mut binder = SqlBinder::new(catalog, BindMode::Strict);
        let mut bound = TypeCoercer::coerce_expr(binder.bind_expr_lent(
            expr,
            &mut self.bind_scope.borrow_mut(),
            params,
        )?);
        let mut used = Vec::new();
        collect_slots_at(&bound, 0, &mut used);
        used.sort_unstable();
        used.dedup();
        remap_slots_at(&mut bound, 0, &used);
        let n = self.ids.len();
        let inputs = used
            .into_iter()
            .map(|s| {
                if s < n {
                    (false, self.ids[s])
                } else {
                    (true, self.ids[s - n])
                }
            })
            .collect();
        Ok(BoundRowExpr {
            expr: bound,
            inputs,
        })
    }
}

/// One item of a `RETURNING` list.
#[derive(Clone, Debug)]
pub enum ReturningItem {
    /// `*` or `table.*`: every live column of a single-table statement.
    Wildcard,
    /// An expression over a single-table row (a plain column included).
    Expr(BoundRowExpr),
    /// An expression over a joined DML row (`UPDATE ... FROM` / `DELETE ... USING`), where
    /// depth-0 `SlotId(i)` indexes `inputs[i]` into the joined row.
    JoinedExpr {
        /// The bound expression.
        expr: TypedExpr,
        /// Joined-row slot index for each depth-0 slot `0..inputs.len()`.
        inputs: Vec<usize>,
    },
}

/// A bound `RETURNING` list.
#[derive(Clone, Debug)]
pub struct BoundReturning {
    /// The output columns (name, type).
    pub columns: Vec<(String, DataType)>,
    /// The items, in order.
    pub items: Vec<ReturningItem>,
}

/// Binds the `RETURNING` list `items` of a statement writing `def`, inferring the types of
/// its positional parameters in `params` (a parameter binds as [`TypedExpr::Param`], to
/// substitute before evaluation).
///
/// # Errors
///
/// As [`RowBinder::bind`] in a `RETURNING` clause; `InvalidQuery` for `table.*` naming
/// another table or past the column limit.
pub(crate) fn bind_returning<C: crate::CatalogLookup>(
    catalog: &C,
    def: &TableDef,
    items: &[SelectItem],
    params: &mut [Option<DataType>],
) -> Result<BoundReturning> {
    bind_returning_with_alias(catalog, def, None, items, params)
}

/// Like [`bind_returning`], with an optional target table alias (which hides the bare table name).
pub(crate) fn bind_returning_with_alias<C: crate::CatalogLookup>(
    catalog: &C,
    def: &TableDef,
    alias: Option<&str>,
    items: &[SelectItem],
    params: &mut [Option<DataType>],
) -> Result<BoundReturning> {
    let clause = RowClause {
        place: "in RETURNING",
        params: true,
        subqueries: true,
    };
    let scope = match alias {
        Some(a) => RowScope::TableWithAlias(def, a),
        None => RowScope::Table(def),
    };
    let binder = RowBinder::new(scope)?;
    let mut cols = Vec::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let wildcard = matches!(
            item,
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _)
        );
        // Each wildcard adds the whole table: check the width before expanding it.
        let add = if wildcard { binder.ids.len() } else { 1 };
        crate::Limit::Columns.check(cols.len().saturating_add(add), || {
            "RETURNING projection".into()
        })?;
        match item {
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _) => {
                if let SelectItem::QualifiedWildcard(qual, _) = item {
                    let ok = match alias {
                        Some(a) => qual == a,
                        None => table_qual_matches(qual, &def.name),
                    };
                    if !ok {
                        let expected = alias.unwrap_or(def.name.name());
                        return Err(qualifier_mismatch(qual, expected, "", clause));
                    }
                }
                cols.extend(
                    def.live_columns()
                        .map(|(_, c)| (c.name.clone(), c.data_type)),
                );
                out.push(ReturningItem::Wildcard);
            }
            SelectItem::Column { col, alias } => {
                let e = binder.bind_inferring_with_catalog(
                    catalog,
                    &SqlExpr::Column(col.clone()),
                    clause,
                    params,
                )?;
                let dt = e.expr.describe_data_type().unwrap_or(DataType::Text);
                cols.push((alias.clone().unwrap_or_else(|| col.column.clone()), dt));
                out.push(ReturningItem::Expr(e));
            }
            SelectItem::Agg { .. } => return Err(not_allowed("aggregate functions are", clause)),
            SelectItem::Expr { expr, alias } => {
                let e = binder.bind_inferring_with_catalog(catalog, expr, clause, params)?;
                let dt = e.expr.describe_data_type().unwrap_or(DataType::Text);
                let out_name = alias.clone().unwrap_or_else(|| {
                    if let SqlExpr::Func { name, args, .. } = expr
                        && name == "JSON_TEXT"
                        && let [
                            SqlExpr::Column(_),
                            SqlExpr::Literal(rizzdb_core::Value::Text(col)),
                        ] = args.as_slice()
                        && matches!(e.expr, TypedExpr::Column(_))
                    {
                        col.to_string()
                    } else {
                        crate::ir::figure_col_name(expr, Some(&e.expr))
                    }
                });
                cols.push((out_name, dt));
                out.push(ReturningItem::Expr(e));
            }
        }
    }
    Ok(BoundReturning {
        columns: cols,
        items: out,
    })
}

/// Checks clause restrictions for an expression bound against a joined DML scope (`UPDATE ... FROM`
/// / `DELETE ... USING`): rejects aggregate and window functions while permitting columns from any
/// in-scope relation, parameters, and subqueries.
fn check_joined_restrictions(expr: &SqlExpr, clause: RowClause<'_>) -> Result<()> {
    if contains_agg(expr) {
        return Err(not_allowed("aggregate functions are", clause));
    }
    // recursion-bounded: SqlExpr height is bounded by parser Limit::TreeDepth
    fn check_windows(e: &SqlExpr, clause: RowClause<'_>) -> Result<()> {
        if matches!(e, SqlExpr::Window(_)) {
            return Err(not_allowed("window functions are", clause));
        }
        if matches!(
            e,
            SqlExpr::Exists { .. } | SqlExpr::ScalarSubquery(_) | SqlExpr::ArraySubquery(_)
        ) {
            return Ok(());
        }
        let mut res = Ok(());
        e.for_each_child(|c| {
            if res.is_ok() {
                res = check_windows(c, clause);
            }
        });
        res
    }
    check_windows(expr, clause)
}

/// Binds an expression against a joined DML `BindScope` and active `WITH` CTEs, remapping depth-0
/// slots to dense `0..inputs.len()` positions and returning `(typed_expr, inputs)`.
pub(crate) fn bind_joined_expr<C: crate::CatalogLookup>(
    catalog: &C,
    scope: &mut BindScope,
    ctes: &[crate::ir::BoundCte],
    expr: &SqlExpr,
    clause: RowClause<'_>,
    params: &mut [Option<DataType>],
) -> Result<(TypedExpr, Vec<usize>)> {
    check_joined_restrictions(expr, clause)?;
    let mut binder = SqlBinder::new(catalog, BindMode::Strict);
    binder.install_outer_ctes(ctes);
    let mut bound = TypeCoercer::coerce_expr(binder.bind_expr_lent(expr, scope, params)?);
    let mut used = Vec::new();
    collect_slots_at(&bound, 0, &mut used);
    used.sort_unstable();
    used.dedup();
    remap_slots_at(&mut bound, 0, &used);
    Ok((bound, used))
}

/// Binds `RETURNING` items against a joined DML `BindScope` (where `FROM`/`USING` columns sit at
/// `0..target_base` and target live columns sit at `target_base..`).
///
/// Matching PostgreSQL, unqualified `RETURNING *` expands target columns first, followed by
/// visible `FROM`/`USING` columns in `FROM`/`USING` order.
pub(crate) fn bind_joined_returning<C: crate::CatalogLookup>(
    catalog: &C,
    scope: &mut BindScope,
    ctes: &[crate::ir::BoundCte],
    target_base: usize,
    items: &[SelectItem],
    params: &mut [Option<DataType>],
) -> Result<BoundReturning> {
    let clause = RowClause {
        place: "in RETURNING",
        params: true,
        subqueries: true,
    };
    let mut cols = Vec::new();
    let mut out = Vec::new();
    for item in items {
        match item {
            SelectItem::Wildcard(_) => {
                // Target columns first, then visible FROM/USING columns in BindScope::star()
                // order (preserving NATURAL JOIN star order, matching PostgreSQL).
                let entries: Vec<_> = scope
                    .star()
                    .filter(|e| e.binding.slot.0 >= target_base)
                    .chain(scope.star().filter(|e| e.binding.slot.0 < target_base))
                    .cloned()
                    .collect();
                crate::Limit::Columns.check(cols.len().saturating_add(entries.len()), || {
                    "RETURNING projection".into()
                })?;
                for entry in entries {
                    let mut expr = TypeCoercer::coerce_expr(entry.to_expr(0));
                    let mut used = Vec::new();
                    collect_slots_at(&expr, 0, &mut used);
                    used.sort_unstable();
                    used.dedup();
                    remap_slots_at(&mut expr, 0, &used);
                    let dt = expr.describe_data_type().unwrap_or(entry.binding.data_type);
                    cols.push((entry.name.clone(), dt));
                    out.push(ReturningItem::JoinedExpr { expr, inputs: used });
                }
            }
            SelectItem::QualifiedWildcard(qual, _) => {
                let entries: Vec<_> = scope.qualified_star(qual).cloned().collect();
                if entries.is_empty() {
                    return Err(Error::UnknownTableName { name: qual.clone() });
                }
                crate::Limit::Columns.check(cols.len().saturating_add(entries.len()), || {
                    "RETURNING projection".into()
                })?;
                for entry in entries {
                    let mut expr = TypeCoercer::coerce_expr(entry.to_expr(0));
                    let mut used = Vec::new();
                    collect_slots_at(&expr, 0, &mut used);
                    used.sort_unstable();
                    used.dedup();
                    remap_slots_at(&mut expr, 0, &used);
                    let dt = expr.describe_data_type().unwrap_or(entry.binding.data_type);
                    cols.push((entry.name.clone(), dt));
                    out.push(ReturningItem::JoinedExpr { expr, inputs: used });
                }
            }
            SelectItem::Column { col, alias } => {
                crate::Limit::Columns.check(cols.len().saturating_add(1), || {
                    "RETURNING projection".into()
                })?;
                let (expr, inputs) = bind_joined_expr(
                    catalog,
                    scope,
                    ctes,
                    &SqlExpr::Column(col.clone()),
                    clause,
                    params,
                )?;
                let dt = expr.describe_data_type().unwrap_or(DataType::Text);
                cols.push((alias.clone().unwrap_or_else(|| col.column.clone()), dt));
                out.push(ReturningItem::JoinedExpr { expr, inputs });
            }
            SelectItem::Agg { .. } => return Err(not_allowed("aggregate functions are", clause)),
            SelectItem::Expr {
                expr: sql_expr,
                alias,
            } => {
                crate::Limit::Columns.check(cols.len().saturating_add(1), || {
                    "RETURNING projection".into()
                })?;
                let (expr, inputs) =
                    bind_joined_expr(catalog, scope, ctes, sql_expr, clause, params)?;
                let dt = expr.describe_data_type().unwrap_or(DataType::Text);
                let out_name = alias
                    .clone()
                    .unwrap_or_else(|| crate::ir::figure_col_name(sql_expr, Some(&expr)));
                cols.push((out_name, dt));
                out.push(ReturningItem::JoinedExpr { expr, inputs });
            }
        }
    }
    Ok(BoundReturning {
        columns: cols,
        items: out,
    })
}

fn table_qual_matches(qual: &str, canonical_table: &rizzdb_core::ObjectName) -> bool {
    qual == canonical_table.name()
}

fn schema_table_matches(
    schema: &str,
    tbl: &str,
    canonical_table: &rizzdb_core::ObjectName,
) -> bool {
    schema == canonical_table.schema() && tbl == canonical_table.name()
}

fn not_allowed(what: &str, clause: RowClause<'_>) -> Error {
    Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: format!("{what} not allowed {}", clause.place),
    }
}

/// The clause restrictions: what the binder alone would accept but the clause does not.
// recursion-bounded: parsed SqlExpr height is bounded by parser Limit::TreeDepth (docs/internals/sql-and-types.md)
fn check_restrictions(expr: &SqlExpr, scope: RowScope<'_>, clause: RowClause<'_>) -> Result<()> {
    match expr {
        SqlExpr::Func { name, args, .. }
            if name == "JSON_TEXT"
                && matches!(
                    args.as_slice(),
                    [SqlExpr::Column(c), SqlExpr::Literal(rizzdb_core::Value::Text(rest))]
                        if c.table.is_some() && !rest.contains('.')
                ) =>
        {
            let [SqlExpr::Column(c), _] = args.as_slice() else {
                unreachable!()
            };
            let sch = c.table.as_deref().expect("checked");
            let is_schema_qual = match scope {
                RowScope::Constant | RowScope::TableWithAlias(_, _) => false,
                RowScope::Table(def) | RowScope::Conflict(def) => {
                    schema_table_matches(sch, &c.column, &def.name)
                }
                RowScope::Columns { table, .. } => schema_table_matches(sch, &c.column, table),
            };
            if is_schema_qual {
                return Ok(());
            }
            for a in args {
                check_restrictions(a, scope, clause)?;
            }
            Ok(())
        }
        SqlExpr::Column(c) => match scope {
            RowScope::Constant => Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!(
                    "column reference {:?} is not allowed {}",
                    c.column, clause.place
                ),
            }),
            RowScope::Table(def) => {
                if let Some(t) = &c.table
                    && !table_qual_matches(t, &def.name)
                    && !def
                        .live_columns()
                        .any(|(_, col)| col.name == *t && col.data_type == DataType::Json)
                {
                    return Err(qualifier_mismatch(t, def.name.name(), "", clause));
                }
                Ok(())
            }
            RowScope::TableWithAlias(def, alias) => {
                if let Some(t) = &c.table
                    && t != alias
                    && !def
                        .live_columns()
                        .any(|(_, col)| col.name == *t && col.data_type == DataType::Json)
                {
                    return Err(qualifier_mismatch(t, alias, "", clause));
                }
                Ok(())
            }
            RowScope::Columns { table, columns } => {
                if let Some(t) = &c.table
                    && !table_qual_matches(t, table)
                    && !columns
                        .iter()
                        .any(|col| col.name == *t && col.data_type == DataType::Json)
                {
                    return Err(qualifier_mismatch(t, table.name(), "", clause));
                }
                Ok(())
            }
            RowScope::Conflict(def) => {
                if let Some(t) = &c.table
                    && !table_qual_matches(t, &def.name)
                    && t != "excluded"
                    && !def
                        .live_columns()
                        .any(|(_, col)| col.name == *t && col.data_type == DataType::Json)
                {
                    return Err(qualifier_mismatch(
                        t,
                        def.name.name(),
                        " or EXCLUDED",
                        clause,
                    ));
                }
                Ok(())
            }
        },
        SqlExpr::Param(_) if !clause.params => Err(not_allowed("parameters are", clause)),
        SqlExpr::Agg { .. } => Err(not_allowed("aggregate functions are", clause)),
        SqlExpr::Window(_) => Err(not_allowed("window functions are", clause)),
        SqlExpr::InSubquery { expr, .. } => {
            if !clause.subqueries {
                return Err(not_allowed("subqueries are", clause));
            }
            check_restrictions(expr, scope, clause)
        }
        SqlExpr::Exists { .. } | SqlExpr::ScalarSubquery(_) | SqlExpr::ArraySubquery(_) => {
            if !clause.subqueries {
                return Err(not_allowed("subqueries are", clause));
            }
            Ok(())
        }
        _ => {
            let mut res = Ok(());
            expr.for_each_child(|c| {
                if res.is_ok() {
                    res = check_restrictions(c, scope, clause);
                }
            });
            res
        }
    }
}

fn qualifier_mismatch(t: &str, table: &str, or: &str, clause: RowClause<'_>) -> Error {
    Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::UndefinedTable,
        message: format!(
            "table qualifier {t:?} does not match target table {table:?}{or} {}",
            clause.place
        ),
    }
}

// recursion-bounded: bound TypedExpr height is bounded by parser Limit::TreeDepth / binder DepthBudget
fn collect_slots_at(e: &TypedExpr, target_depth: u16, out: &mut Vec<usize>) {
    match e {
        TypedExpr::Column(b) if b.depth == target_depth => out.push(b.slot.0),
        TypedExpr::ScalarSubquery { subquery, .. }
        | TypedExpr::Exists { subquery, .. }
        | TypedExpr::ArraySubquery { subquery, .. } => {
            collect_select_slots(subquery, target_depth + 1, out);
        }
        TypedExpr::InSubquery { expr, subquery, .. } => {
            collect_slots_at(expr, target_depth, out);
            collect_select_slots(subquery, target_depth + 1, out);
        }
        TypedExpr::RowInSubquery {
            exprs, subquery, ..
        } => {
            for ex in exprs {
                collect_slots_at(ex, target_depth, out);
            }
            collect_select_slots(subquery, target_depth + 1, out);
        }
        _ => e.for_each_child(|c| collect_slots_at(c, target_depth, out)),
    }
}

// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
fn collect_select_slots(s: &crate::ir::BoundSelect, target_depth: u16, out: &mut Vec<usize>) {
    for cte in &s.ctes {
        collect_select_slots(&cte.query, target_depth + 1, out);
        if let Some(rec) = &cte.recursive_term {
            collect_select_slots(rec, target_depth + 1, out);
        }
    }
    if let Some(from) = &s.from {
        collect_from_slots(from, target_depth, out);
    }
    for j in &s.joins {
        collect_from_slots(&j.right, target_depth, out);
        if let Some(on) = &j.on {
            collect_slots_at(on, target_depth, out);
        }
    }
    if let Some(f) = &s.filter {
        collect_slots_at(f, target_depth, out);
    }
    for g in &s.group_by {
        collect_slots_at(g, target_depth, out);
    }
    if let Some(h) = &s.having {
        collect_slots_at(h, target_depth, out);
    }
    for p in &s.projections {
        collect_slots_at(&p.expr, target_depth, out);
    }
    for target in &s.distinct_on {
        if let crate::ir::BoundOrderTarget::Expr(e) = target {
            collect_slots_at(e, target_depth, out);
        }
    }
    for o in &s.order_by {
        if let crate::ir::BoundOrderTarget::Expr(e) = &o.target {
            collect_slots_at(e, target_depth, out);
        }
    }
    for e in s.limit_expr.iter().chain(s.offset_expr.iter()) {
        collect_slots_at(e, target_depth, out);
    }
    for ub in &s.unions {
        collect_select_slots(&ub.select, target_depth, out);
    }
}

// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
fn collect_from_slots(from: &crate::ir::BoundFrom, target_depth: u16, out: &mut Vec<usize>) {
    match from {
        crate::ir::BoundFrom::Subquery { query, .. } => {
            collect_select_slots(query, target_depth + 1, out);
        }
        crate::ir::BoundFrom::TableFunc { args, .. } => {
            for a in args {
                collect_slots_at(a, target_depth, out);
            }
        }
        crate::ir::BoundFrom::Table { .. }
        | crate::ir::BoundFrom::CteRef { .. }
        | crate::ir::BoundFrom::Virtual { .. } => {}
    }
}

// recursion-bounded: bound TypedExpr height is bounded by parser Limit::TreeDepth / binder DepthBudget
fn remap_slots_at(e: &mut TypedExpr, target_depth: u16, used: &[usize]) {
    match e {
        TypedExpr::Column(b) if b.depth == target_depth => {
            if let Ok(p) = used.binary_search(&b.slot.0) {
                b.slot = crate::ir::SlotId(p);
            }
        }
        TypedExpr::ScalarSubquery { subquery, .. }
        | TypedExpr::Exists { subquery, .. }
        | TypedExpr::ArraySubquery { subquery, .. } => {
            remap_select_slots(subquery, target_depth + 1, used);
        }
        TypedExpr::InSubquery { expr, subquery, .. } => {
            remap_slots_at(expr, target_depth, used);
            remap_select_slots(subquery, target_depth + 1, used);
        }
        TypedExpr::RowInSubquery {
            exprs, subquery, ..
        } => {
            for ex in exprs {
                remap_slots_at(ex, target_depth, used);
            }
            remap_select_slots(subquery, target_depth + 1, used);
        }
        _ => e.for_each_child_mut(|c| remap_slots_at(c, target_depth, used)),
    }
}

// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
fn remap_select_slots(s: &mut crate::ir::BoundSelect, target_depth: u16, used: &[usize]) {
    for r in &mut s.outer_refs {
        if r.depth == target_depth
            && let Ok(p) = used.binary_search(&r.slot.0)
        {
            r.slot = crate::ir::SlotId(p);
        }
    }
    for cte in &mut s.ctes {
        remap_select_slots(&mut cte.query, target_depth + 1, used);
        if let Some(rec) = &mut cte.recursive_term {
            remap_select_slots(rec, target_depth + 1, used);
        }
    }
    if let Some(from) = &mut s.from {
        remap_from_slots(from, target_depth, used);
    }
    for j in &mut s.joins {
        remap_from_slots(&mut j.right, target_depth, used);
        if let Some(on) = &mut j.on {
            remap_slots_at(on, target_depth, used);
        }
    }
    if let Some(f) = &mut s.filter {
        remap_slots_at(f, target_depth, used);
    }
    for g in &mut s.group_by {
        remap_slots_at(g, target_depth, used);
    }
    if let Some(h) = &mut s.having {
        remap_slots_at(h, target_depth, used);
    }
    for p in &mut s.projections {
        remap_slots_at(&mut p.expr, target_depth, used);
    }
    for target in &mut s.distinct_on {
        if let crate::ir::BoundOrderTarget::Expr(e) = target {
            remap_slots_at(e, target_depth, used);
        }
    }
    for o in &mut s.order_by {
        if let crate::ir::BoundOrderTarget::Expr(e) = &mut o.target {
            remap_slots_at(e, target_depth, used);
        }
    }
    for e in s.limit_expr.iter_mut().chain(s.offset_expr.iter_mut()) {
        remap_slots_at(e, target_depth, used);
    }
    for ub in &mut s.unions {
        remap_select_slots(&mut ub.select, target_depth, used);
    }
}

// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
fn remap_from_slots(from: &mut crate::ir::BoundFrom, target_depth: u16, used: &[usize]) {
    match from {
        crate::ir::BoundFrom::Subquery { query, .. } => {
            remap_select_slots(query, target_depth + 1, used);
        }
        crate::ir::BoundFrom::TableFunc { args, .. } => {
            for a in args {
                remap_slots_at(a, target_depth, used);
            }
        }
        crate::ir::BoundFrom::Table { .. }
        | crate::ir::BoundFrom::CteRef { .. }
        | crate::ir::BoundFrom::Virtual { .. } => {}
    }
}

/// The `CHECK` constraints of `def` (name, expression over its row).
///
/// # Errors
///
/// A constraint that no longer parses or binds against the table.
pub fn bind_checks(def: &TableDef) -> Result<Vec<(Option<String>, BoundRowExpr)>> {
    bind_checks_with_catalog(&EmptyCatalog, def)
}

/// The `CHECK` constraints of `def`, bound with `catalog` available for user-defined enum types.
///
/// # Errors
///
/// A constraint that no longer parses or binds against the table.
pub fn bind_checks_with_catalog<C: crate::CatalogLookup>(
    catalog: &C,
    def: &TableDef,
) -> Result<Vec<(Option<String>, BoundRowExpr)>> {
    if def.constraints.checks.is_empty() {
        return Ok(Vec::new());
    }
    let binder = RowBinder::new(RowScope::Table(def))?;
    let check = RowClause {
        place: "in CHECK constraint",
        params: false,
        subqueries: false,
    };
    def.constraints
        .checks
        .iter()
        .map(|c| {
            Ok((
                c.name.clone(),
                binder.bind_sql_with_catalog(catalog, &c.expr, check)?,
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_sql_expr;

    fn clause() -> RowClause<'static> {
        RowClause {
            place: "in TEST",
            params: false,
            subqueries: false,
        }
    }

    #[test]
    fn restrictions_name_the_clause() {
        for (sql, msg) in [
            ("a", "column reference \"a\" is not allowed in TEST"),
            ("$1", "parameters are not allowed in TEST"),
            ("count(*)", "aggregate functions are not allowed in TEST"),
            ("(SELECT 1)", "subqueries are not allowed in TEST"),
        ] {
            let e = parse_sql_expr(sql).unwrap();
            let err = BoundRowExpr::bind(&e, RowScope::Constant, clause()).unwrap_err();
            assert!(err.to_string().contains(msg), "{sql}: {err}");
        }
    }

    #[test]
    fn columns_scope_binds_by_position_and_checks_the_qualifier() {
        let col = |name: &str, data_type| ColumnDef {
            name: name.to_owned(),
            data_type,
            nullable: true,
        };
        let cols = vec![col("a", DataType::Int64), col("b", DataType::Text)];
        let tbl = rizzdb_core::ObjectName::in_public("t");
        let scope = RowScope::Columns {
            table: &tbl,
            columns: &cols,
        };
        let e = parse_sql_expr("t.b = 'x' AND a > 1").unwrap();
        let b = BoundRowExpr::bind(&e, scope, clause()).unwrap();
        assert_eq!(
            b.inputs,
            vec![(false, ColumnId::new(0)), (false, ColumnId::new(1))]
        );
        let e = parse_sql_expr("u.a > 1").unwrap();
        let err = BoundRowExpr::bind(&e, scope, clause()).unwrap_err();
        assert!(
            err.to_string().contains("does not match target table"),
            "{err}"
        );
    }
}
