//! Parse once, bind once: the bound statement the execution layer consumes (ADR-0079).
//!
//! [`parse`] turns SQL text into an opaque [`Parsed`]; [`bind`] turns it into a
//! [`BoundStatement`] against a catalog and the parameter types a client declared. A bound
//! query keeps its parameters as [`TypedExpr::Param`] nodes, so a prepared statement is bound
//! once and executed with any values of its parameter types, and every node carries a concrete
//! type ([`check_final_types`]): execution never repairs a type from the values it meets
//! (target architecture principles 1 and 2).

#[cfg(not(feature = "std"))]
use crate::alloc_prelude::{Box, String, ToOwned, Vec, format, vec};

use rizzdb_core::{DataType, Error, Result, Value};

use crate::coercion::bind_and_coerce_select;
use crate::ir::{BindMode, BoundFrom, BoundOrderTarget, BoundSelect, ExprType, TypedExpr};
use crate::parser::Statement;
use crate::{CatalogLookup, Limit};

/// A parsed SQL statement. Its syntax tree is private to `rizzdb-sql`; [`bind`] is the only way
/// to an executable form.
#[derive(Clone, Debug, PartialEq)]
pub struct Parsed {
    stmt: Statement,
    param_count: usize,
}

/// What a statement does, without its syntax tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StatementKind {
    /// `SELECT` (with `WITH`, `UNION` and `VALUES` forms).
    Query,
    /// `EXPLAIN [ANALYZE | LOGICAL] ...`.
    Explain,
    /// `INSERT`.
    Insert,
    /// `UPDATE`.
    Update,
    /// `DELETE`.
    Delete,
    /// `BEGIN` / `START TRANSACTION`.
    Begin,
    /// `COMMIT` / `END`.
    Commit,
    /// `ROLLBACK` / `ABORT`.
    Rollback,
    /// `SAVEPOINT name`.
    Savepoint(String),
    /// `RELEASE [SAVEPOINT] name`.
    ReleaseSavepoint(String),
    /// `ROLLBACK TO [SAVEPOINT] name`.
    RollbackToSavepoint(String),
    /// DDL and maintenance statements (`CREATE`, `DROP`, `ALTER`, `TRUNCATE`, `CHECKPOINT`, ...).
    Utility,
}

/// Parses one SQL statement (a trailing `;` is optional).
pub fn parse(sql: &str) -> Result<Parsed> {
    parse_with_token_limit(sql, Limit::Tokens.max())
}

/// [`parse`] with tokenization capped at `max_tokens` (at most [`Limit::Tokens`]).
pub fn parse_with_token_limit(sql: &str, max_tokens: usize) -> Result<Parsed> {
    let (stmt, param_count) = crate::parser::parse_sql_counting_params(sql, max_tokens)?;
    Ok(Parsed { stmt, param_count })
}

impl Parsed {
    /// The highest positional parameter `$n` the statement references (0 for none).
    #[must_use]
    pub fn param_count(&self) -> usize {
        self.param_count
    }

    /// What the statement does.
    #[must_use]
    pub fn kind(&self) -> StatementKind {
        match &self.stmt {
            Statement::Select(_) => StatementKind::Query,
            Statement::Explain { .. } => StatementKind::Explain,
            Statement::Insert { .. } => StatementKind::Insert,
            Statement::Update { .. } => StatementKind::Update,
            Statement::Delete { .. } => StatementKind::Delete,
            Statement::Begin => StatementKind::Begin,
            Statement::Commit => StatementKind::Commit,
            Statement::Rollback => StatementKind::Rollback,
            Statement::Savepoint { name } => StatementKind::Savepoint(name.clone()),
            Statement::ReleaseSavepoint { name } => StatementKind::ReleaseSavepoint(name.clone()),
            Statement::RollbackToSavepoint { name } => {
                StatementKind::RollbackToSavepoint(name.clone())
            }
            Statement::Utility(_) => StatementKind::Utility,
        }
    }

    /// Whether executing the statement returns rows (`SELECT`, `EXPLAIN`, DML with `RETURNING`).
    #[must_use]
    pub fn returns_rows(&self) -> bool {
        match &self.stmt {
            Statement::Select(_) | Statement::Explain { .. } => true,
            Statement::Insert { returning, .. }
            | Statement::Update { returning, .. }
            | Statement::Delete { returning, .. } => returning.is_some(),
            _ => false,
        }
    }

    /// Whether executing this statement may acquire row locks (`SELECT ... FOR UPDATE/SHARE`,
    /// including nested CTEs, derived tables, subqueries, set-operation branches, and
    /// `EXPLAIN ANALYZE` wrapping any locking query).
    #[must_use]
    pub fn is_locking_select(&self) -> bool {
        match &self.stmt {
            Statement::Select(s) => select_has_locking(s),
            Statement::Explain {
                analyze: true,
                query,
                ..
            } => select_has_locking(query),
            _ => false,
        }
    }

    pub(crate) fn stmt(&self) -> &Statement {
        &self.stmt
    }

    /// The catalog statement, for DDL and maintenance.
    #[must_use]
    pub fn utility(&self) -> Option<&crate::utility::Utility> {
        match &self.stmt {
            Statement::Utility(u) => Some(u),
            _ => None,
        }
    }

    /// For `EXPLAIN [ANALYZE]`: whether it is `ANALYZE`, and the explained query.
    #[must_use]
    pub fn explained(&self) -> Option<(bool, Self)> {
        match &self.stmt {
            Statement::Explain { analyze, query, .. } => Some((
                *analyze,
                Self {
                    stmt: Statement::Select(query.clone()),
                    param_count: self.param_count,
                },
            )),
            _ => None,
        }
    }

    /// This statement bound with `param_count` parameters (the values a caller passes, which
    /// may be more than it references).
    #[must_use]
    pub fn with_param_count(&self, param_count: usize) -> Self {
        Self {
            stmt: self.stmt.clone(),
            param_count,
        }
    }

    /// A conservative estimate of the heap bytes this statement holds, for memory budgets.
    #[must_use]
    pub fn estimated_bytes(&self) -> usize {
        core::mem::size_of::<Self>()
            .saturating_add(crate::estimate::estimate_stmt_bytes(&self.stmt))
    }

    /// For an `UPDATE` or `DELETE`: the statement with the integer, text and boolean literals it
    /// assigns to columns, or compares columns with in the conjunctions and disjunctions of its
    /// `WHERE`, replaced by parameters numbered after its `param_count`, and those literals in
    /// order. `None` when it has none. Writes that differ only in those literals share this
    /// shape (ADR-0079).
    #[must_use]
    pub fn literals_as_params(&self) -> Option<(Self, Vec<Value>)> {
        use crate::parser::{SqlExpr, SqlUpdateExpr};
        // recursion-bounded: parsed WHERE expression height is bounded by Limit::TreeDepth (ADR-0066)
        fn comparisons(e: &mut SqlExpr, take: &mut impl FnMut(&mut SqlExpr)) {
            match e {
                SqlExpr::And(a, b) | SqlExpr::Or(a, b) => {
                    comparisons(a, take);
                    comparisons(b, take);
                }
                SqlExpr::Not(a) => comparisons(a, take),
                SqlExpr::Cmp(_, a, b) => match (&**a, &**b) {
                    (SqlExpr::Column(_), SqlExpr::Literal(_)) => take(b),
                    (SqlExpr::Literal(_), SqlExpr::Column(_)) => take(a),
                    _ => {}
                },
                _ => {}
            }
        }
        if !matches!(
            self.stmt,
            Statement::Update { .. } | Statement::Delete { .. }
        ) {
            return None;
        }
        let first = self.param_count;
        let mut stmt = self.stmt.clone();
        let mut literals = Vec::new();
        let mut take = |e: &mut SqlExpr| {
            if let SqlExpr::Literal(v) = e
                && matches!(
                    v,
                    Value::Int16(_)
                        | Value::Int32(_)
                        | Value::Int64(_)
                        | Value::Text(_)
                        | Value::Bool(_)
                )
            {
                literals.push(core::mem::replace(v, Value::Null));
                *e = SqlExpr::Param(first + literals.len());
            }
        };
        match &mut stmt {
            Statement::Update {
                assignments,
                filter,
                ..
            } => {
                for (_, a) in assignments.iter_mut() {
                    if let SqlUpdateExpr::Expr(e) = a {
                        take(e);
                    }
                }
                if let Some(f) = filter {
                    comparisons(f, &mut take);
                }
            }
            Statement::Delete {
                filter: Some(f), ..
            } => comparisons(f, &mut take),
            _ => {}
        }
        let param_count = first + literals.len();
        (!literals.is_empty()).then_some((Self { stmt, param_count }, literals))
    }
}

/// A statement bound against a catalog: names resolved to slots, every type final.
#[derive(Clone, Debug)]
pub enum BoundStatement {
    /// A `SELECT`.
    Query(Box<BoundQuery>),
    /// A `DELETE`.
    Delete(Box<BoundDelete>),
    /// An `UPDATE`.
    Update(Box<BoundUpdate>),
    /// An `INSERT`.
    Insert(Box<BoundInsert>),
    /// A statement without a bound form yet; the engine runs it from its kind.
    Other(StatementKind),
}

/// A bound `DELETE`: the rows it removes are the rows of [`Self::target`], a `SELECT` of every
/// live column of the table through the statement's `WHERE`.
#[derive(Clone, Debug)]
pub struct BoundDelete {
    /// The table.
    pub table: rizzdb_core::TableId,
    /// Its definition in the catalog the statement was bound against.
    pub def: alloc::sync::Arc<rizzdb_core::TableDef>,
    /// `SELECT * FROM table WHERE ...`, coerced like a query.
    pub target: BoundSelect,
    /// The `RETURNING` list over each removed row.
    pub returning: Option<crate::row_bind::BoundReturning>,
    /// The type of each parameter `$1..=$n`.
    pub params: Vec<DataType>,
}

/// A bound `UPDATE`: the rows it changes are the rows of [`Self::target`], as for
/// [`BoundDelete`].
#[derive(Clone, Debug)]
pub struct BoundUpdate {
    /// The table.
    pub table: rizzdb_core::TableId,
    /// Its definition in the catalog the statement was bound against.
    pub def: alloc::sync::Arc<rizzdb_core::TableDef>,
    /// `SELECT * FROM table WHERE ...`, coerced like a query.
    pub target: BoundSelect,
    /// Each assigned column and its new value, in statement order.
    pub assignments: Vec<(rizzdb_core::ColumnId, BoundAssign)>,
    /// The table's `CHECK` constraints (name, expression over the new row).
    pub checks: Vec<(Option<String>, crate::row_bind::BoundRowExpr)>,
    /// The `RETURNING` list over each new row.
    pub returning: Option<crate::row_bind::BoundReturning>,
    /// The type of each parameter `$1..=$n`.
    pub params: Vec<DataType>,
}

/// A bound `INSERT`.
#[derive(Clone, Debug)]
pub struct BoundInsert {
    /// The table.
    pub table: rizzdb_core::TableId,
    /// Its definition in the catalog the statement was bound against.
    pub def: alloc::sync::Arc<rizzdb_core::TableDef>,
    /// The columns the source fills, in order.
    pub slots: Vec<rizzdb_core::ColumnId>,
    /// Optional `OVERRIDING {SYSTEM | USER} VALUE` modifier.
    pub overriding: Option<crate::parser::OverridingKind>,
    /// Identity columns whose `SELECT` source values are overridden with their `DEFAULT`.
    pub overridden_slots: Vec<rizzdb_core::ColumnId>,
    /// The rows to insert.
    pub source: BoundInsertSource,
    /// The default expression of each column that has one (SQL text, bound constant).
    pub defaults: Vec<(rizzdb_core::ColumnId, String, crate::row_bind::BoundRowExpr)>,
    /// The table's `CHECK` constraints (name, expression over the new row).
    pub checks: Vec<(Option<String>, crate::row_bind::BoundRowExpr)>,
    /// `ON CONFLICT`: what a row that conflicts with an existing one does instead.
    pub on_conflict: Option<BoundOnConflict>,
    /// The `RETURNING` list over each new row.
    pub returning: Option<crate::row_bind::BoundReturning>,
    /// The type of each parameter `$1..=$n`.
    pub params: Vec<DataType>,
}

/// A bound `ON CONFLICT` clause.
#[derive(Clone, Debug)]
pub struct BoundOnConflict {
    /// The arbiter columns, sorted (`None`: any unique constraint).
    pub target: Option<Vec<rizzdb_core::ColumnId>>,
    /// `DO UPDATE`: the assignments over the existing and the `EXCLUDED` row, and the
    /// condition that must hold for the update; `None` is `DO NOTHING`.
    pub update: Option<ConflictUpdate>,
}

/// The assignments of `ON CONFLICT DO UPDATE` and its `WHERE` condition.
pub type ConflictUpdate = (
    Vec<(rizzdb_core::ColumnId, BoundAssign)>,
    Option<crate::row_bind::BoundRowExpr>,
);

/// The rows an `INSERT` writes.
#[derive(Clone, Debug)]
pub enum BoundInsertSource {
    /// `VALUES`: each row's values for the leading slots (a short row leaves the rest to
    /// their defaults).
    Values(Vec<Vec<BoundAssign>>),
    /// A query whose columns fill the slots.
    Select(Box<BoundSelect>),
}

/// The new value of an assigned column.
#[derive(Clone, Debug)]
pub enum BoundAssign {
    /// `DEFAULT`: the column's default expression (its SQL text and the bound constant), or
    /// its storage default when it has none.
    Default(Option<(String, crate::row_bind::BoundRowExpr)>),
    /// A value fixed at binding: a decimal or text literal parsed for the column's type.
    Literal(Value),
    /// An expression over the old row (a constant in `VALUES`).
    Expr(crate::row_bind::BoundRowExpr),
}

/// A bound `SELECT`.
#[derive(Clone, Debug)]
pub struct BoundQuery {
    /// The coerced query; parameters are [`TypedExpr::Param`] nodes.
    pub select: BoundSelect,
    /// The type of each parameter `$1..=$n`.
    pub params: Vec<DataType>,
    /// The output columns: the statement's description.
    pub columns: Vec<(String, DataType)>,
}

/// Binds `parsed` against `catalog`. `param_hints[i]` is the declared type of `$i+1` (`None`
/// when the client left it to the server); a parameter no hint and no context types is `Text`.
pub fn bind(
    parsed: &Parsed,
    catalog: &impl CatalogLookup,
    param_hints: &[Option<DataType>],
) -> Result<BoundStatement> {
    let select = match &parsed.stmt {
        Statement::Select(select) => select,
        Statement::Delete {
            table,
            filter,
            returning,
        } => {
            return bind_delete(
                parsed,
                catalog,
                param_hints,
                table,
                filter.as_ref(),
                returning.as_deref(),
            );
        }
        Statement::Update {
            table,
            assignments,
            filter,
            returning,
        } => {
            return bind_update(
                parsed,
                catalog,
                param_hints,
                table,
                assignments,
                filter.as_ref(),
                returning.as_deref(),
            );
        }
        Statement::Insert {
            table,
            columns,
            overriding,
            source,
            on_conflict,
            returning,
        } => {
            return bind_insert(
                parsed,
                catalog,
                param_hints,
                table,
                columns.as_deref(),
                *overriding,
                source,
                on_conflict.as_ref(),
                returning.as_deref(),
            );
        }
        _ => return Ok(BoundStatement::Other(parsed.kind())),
    };
    Ok(BoundStatement::Query(Box::new(bind_select_query(
        select,
        parsed.param_count,
        catalog,
        param_hints,
    )?)))
}

fn alloc_param_slots(
    param_count: usize,
    param_hints: &[Option<DataType>],
) -> Result<Vec<Option<DataType>>> {
    let n = param_count.max(param_hints.len());
    Limit::ParamIndex.check(n, || "statement".to_owned())?;
    let mut params: Vec<Option<DataType>> = vec![None; n.min(Limit::ParamIndex.max())];
    params[..param_hints.len()].copy_from_slice(param_hints);
    Ok(params)
}

/// Binds, coerces, and finalizes a `SELECT` statement (shared by [`bind`] and `DESCRIBE` on
/// `EXPLAIN`).
pub(crate) fn bind_select_query(
    select: &crate::parser::SelectStmt,
    param_count: usize,
    catalog: &impl CatalogLookup,
    param_hints: &[Option<DataType>],
) -> Result<BoundQuery> {
    let mut params = alloc_param_slots(param_count, param_hints)?;
    let mut bound = bind_and_coerce_select(catalog, select, BindMode::Strict, &mut params)?;
    if !params.is_empty() {
        // A parameter typed by a later occurrence was bound untyped at its earlier ones, and so
        // were the nodes above them: bind again with every parameter's type known.
        for p in &mut params {
            p.get_or_insert(DataType::Text);
        }
        bound = bind_and_coerce_select(catalog, select, BindMode::Strict, &mut params)?;
    }
    finalize_select(&mut bound);
    check_final_types(&bound)?;
    let params = params
        .into_iter()
        .map(|p| p.unwrap_or(DataType::Text))
        .collect();
    Ok(BoundQuery {
        columns: bound.output_schema.clone(),
        params,
        select: bound,
    })
}

/// Binds a view's `SELECT` SQL against `catalog`, expanding `*` and `qual.*` wildcards into
/// explicit qualified column references and extracting direct ID-based [`rizzdb_core::ViewDep`]
/// entries (`ADR-0099`).
pub fn bind_view_definition(
    sql: &str,
    catalog: &impl CatalogLookup,
) -> Result<(BoundSelect, String, Vec<rizzdb_core::ViewDep>)> {
    let stmt = crate::parser::parse_select_only(sql)?;
    let mut binder = crate::SqlBinder::new(catalog, BindMode::Strict);
    binder.enable_view_capture();
    let mut bound = binder.bind_select(&stmt, &mut [])?;
    finalize_select(&mut bound);
    check_final_types(&bound)?;
    let (deps, mut raw_expansions) = binder.take_view_capture();
    // Qualify unqualified sequence-name string literals in `nextval('seq')` / `currval('seq')` /
    // `setval('seq', ...)` (including `'seq'::regclass`) at bind time so later `search_path`
    // changes cannot redirect view evaluation to a different schema.
    if let Ok(tokens) = crate::lexer::tokenize_spanned(sql) {
        for win in tokens.windows(3) {
            let (crate::lexer::Token::Ident(fn_name), _, _) = &win[0] else {
                continue;
            };
            if !(fn_name.eq_ignore_ascii_case("nextval")
                || fn_name.eq_ignore_ascii_case("currval")
                || fn_name.eq_ignore_ascii_case("setval"))
            {
                continue;
            }
            if !matches!(win[1].0, crate::lexer::Token::LParen) {
                continue;
            }
            if let (crate::lexer::Token::Str(seq_raw), start, end) = &win[2]
                && !seq_raw.contains('.')
                && let Some((schema, bare)) = catalog.resolve_sequence(seq_raw)
            {
                let qualified_ident = crate::quote_qualified_ident_if_needed(&schema, &bare);
                let qualified = format!("'{}'", qualified_ident.replace('\'', "''"));
                raw_expansions.push((*start, *end, qualified));
            }
        }
    }
    // Deduplicate identical spans (e.g., recursive CTE re-binding after widening), keeping last.
    let mut expansions: Vec<(usize, usize, String)> = Vec::new();
    for (start, end, text) in raw_expansions {
        if let Some(existing) = expansions
            .iter_mut()
            .find(|(s, e, _)| *s == start && *e == end)
        {
            existing.2 = text;
        } else {
            expansions.push((start, end, text));
        }
    }
    // Splice right-to-left so earlier byte offsets stay valid.
    expansions.sort_by_key(|a| core::cmp::Reverse(a.0));
    let mut expanded_sql = sql.to_owned();
    let mut last_start = usize::MAX;
    for (start, end, replacement) in expansions {
        if start <= end && end <= expanded_sql.len() && end <= last_start {
            expanded_sql.replace_range(start..end, &replacement);
            last_start = start;
        }
    }
    Ok((bound, expanded_sql, deps))
}

/// `SELECT * FROM table [WHERE filter]`: the rows a `DELETE` or `UPDATE` of `table` targets.
fn target_select(
    table: &str,
    filter: Option<&crate::parser::SqlExpr>,
) -> crate::parser::SelectStmt {
    crate::parser::SelectStmt {
        ctes: Vec::new(),
        recursive: false,
        distinct: false,
        items: vec![crate::parser::SelectItem::Wildcard(None)],
        from: Some(crate::parser::TableRef {
            name: table.to_owned(),
            alias: None,
            subquery: None,
            table_func: None,
            with_ordinality: false,
            column_aliases: Vec::new(),
            name_span: None,
        }),
        joins: Vec::new(),
        filter: filter.cloned(),
        group_by: Vec::new(),
        having: None,
        windows: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
        locking: Vec::new(),
    }
}

/// What a `DELETE` or `UPDATE` binds: its target `SELECT`, its table, the clauses `extra`
/// binds over the table's row, and its parameter types; `None` when the target is not a base
/// table. Binds twice when the statement has parameters, as [`bind`] does.
type Target<X> = (
    BoundSelect,
    rizzdb_core::TableId,
    alloc::sync::Arc<rizzdb_core::TableDef>,
    X,
    Vec<DataType>,
);

fn resolve_writable_table_id(
    catalog: &impl CatalogLookup,
    table: &str,
) -> Result<rizzdb_core::TableId> {
    match catalog.resolve_relation(table)? {
        crate::ResolvedRelation::Table { id, .. } => Ok(id),
        crate::ResolvedRelation::View { .. } => Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("cannot modify view {table:?}"),
        }),
    }
}

fn bind_target<X>(
    parsed: &Parsed,
    catalog: &impl CatalogLookup,
    param_hints: &[Option<DataType>],
    table: &str,
    filter: Option<&crate::parser::SqlExpr>,
    extra: impl Fn(&rizzdb_core::TableDef, &mut Vec<Option<DataType>>) -> Result<X>,
) -> Result<Option<Target<X>>> {
    // The row clauses bind before the filter, so their errors come first.
    let def = catalog.table_def(resolve_writable_table_id(catalog, table)?)?;
    let select = target_select(table, filter);
    let mut params = alloc_param_slots(parsed.param_count, param_hints)?;
    let bind_all = |params: &mut Vec<Option<DataType>>| -> Result<Option<_>> {
        let x = extra(&def, params)?;
        let target = bind_and_coerce_select(catalog, &select, BindMode::Strict, params)?;
        let Some(BoundFrom::Table { table_id, def, .. }) = &target.from else {
            return Ok(None);
        };
        let (table_id, def) = (*table_id, def.clone());
        Ok(Some((target, table_id, def, x)))
    };
    let Some(mut bound) = bind_all(&mut params)? else {
        return Ok(None);
    };
    if !params.is_empty() {
        for p in &mut params {
            p.get_or_insert(DataType::Text);
        }
        let Some(again) = bind_all(&mut params)? else {
            return Ok(None);
        };
        bound = again;
    }
    let (mut target, table, def, x) = bound;
    finalize_select(&mut target);
    check_final_types(&target)?;
    let params = params
        .into_iter()
        .map(|p| p.unwrap_or(DataType::Text))
        .collect();
    Ok(Some((target, table, def, x, params)))
}

fn bind_delete(
    parsed: &Parsed,
    catalog: &impl CatalogLookup,
    param_hints: &[Option<DataType>],
    table: &str,
    filter: Option<&crate::parser::SqlExpr>,
    returning: Option<&[crate::parser::SelectItem]>,
) -> Result<BoundStatement> {
    let bound = bind_target(
        parsed,
        catalog,
        param_hints,
        table,
        filter,
        |def, params| {
            returning
                .map(|items| {
                    let mut ret = crate::row_bind::bind_returning(catalog, def, items, params)?;
                    finalize_returning(&mut ret);
                    Ok::<_, Error>(ret)
                })
                .transpose()
        },
    )?;
    let Some((target, table, def, returning, params)) = bound else {
        return Ok(BoundStatement::Other(parsed.kind()));
    };
    Ok(BoundStatement::Delete(Box::new(BoundDelete {
        table,
        def,
        target,
        returning,
        params,
    })))
}

/// What [`bind_update`] binds over the row.
type UpdateClauses = (
    Vec<(rizzdb_core::ColumnId, BoundAssign)>,
    Vec<(Option<String>, crate::row_bind::BoundRowExpr)>,
    Option<crate::row_bind::BoundReturning>,
);

#[allow(clippy::too_many_arguments)]
fn bind_update(
    parsed: &Parsed,
    catalog: &impl CatalogLookup,
    param_hints: &[Option<DataType>],
    table: &str,
    assignments: &[(String, crate::parser::SqlUpdateExpr)],
    filter: Option<&crate::parser::SqlExpr>,
    returning: Option<&[crate::parser::SelectItem]>,
) -> Result<BoundStatement> {
    let bound = bind_target(
        parsed,
        catalog,
        param_hints,
        table,
        filter,
        |def, params| update_clauses(catalog, def, assignments, returning, params),
    )?;
    let Some((target, table, def, (assignments, checks, returning), params)) = bound else {
        return Ok(BoundStatement::Other(parsed.kind()));
    };
    Ok(BoundStatement::Update(Box::new(BoundUpdate {
        table,
        def,
        target,
        assignments,
        checks,
        returning,
        params,
    })))
}

fn update_clauses(
    catalog: &impl CatalogLookup,
    def: &rizzdb_core::TableDef,
    assignments: &[(String, crate::parser::SqlUpdateExpr)],
    returning: Option<&[crate::parser::SelectItem]>,
    params: &mut [Option<DataType>],
) -> Result<UpdateClauses> {
    use crate::parser::{SqlExpr, SqlUpdateExpr};
    use crate::row_bind::{RowBinder, RowClause, RowScope};
    let binder = RowBinder::new(RowScope::Table(def))?;
    let set = RowClause {
        place: "in UPDATE SET expression",
        params: true,
        subqueries: true,
    };
    let mut out: Vec<(rizzdb_core::ColumnId, BoundAssign)> = Vec::with_capacity(assignments.len());
    for (name, expr) in assignments {
        let id = def
            .live_column_named(name)
            .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
        if out.iter().any(|(prev, _)| *prev == id) {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("column {name:?} assigned more than once in UPDATE"),
            });
        }
        let ty = def.columns[id.index()].data_type;
        let assign = match expr {
            SqlUpdateExpr::Default => {
                BoundAssign::Default(match def.constraints.default_exprs.get(&id) {
                    Some(sql) => Some((sql.clone(), bind_default(sql)?)),
                    None => None,
                })
            }
            SqlUpdateExpr::DecimalLiteral(text) => {
                let v = match ty.parse_decimal_literal(text)? {
                    Some(v) => v,
                    None => finite_float(text)?.coerce_numeric_literal(ty)?,
                };
                check_assign_literal(id, ty, &v)?;
                BoundAssign::Literal(v)
            }
            SqlUpdateExpr::Expr(SqlExpr::Literal(Value::Text(text))) if ty != DataType::Text => {
                BoundAssign::Literal(ty.parse_assignment_value(text)?)
            }
            SqlUpdateExpr::Expr(SqlExpr::Literal(v)) => {
                check_assign_literal(id, ty, v)?;
                BoundAssign::Literal(v.clone())
            }
            SqlUpdateExpr::Expr(e) => {
                hint_param(e, ty, params);
                let mut bound = binder.bind_inferring_with_catalog(catalog, e, set, params)?;
                finalize_expr(&mut bound.expr, Some(ty));
                check_assign_expr(id, ty, &mut bound.expr)?;
                BoundAssign::Expr(bound)
            }
        };
        out.push((id, assign));
    }
    let checks = crate::row_bind::bind_checks(def)?;
    let returning = returning
        .map(|items| {
            let mut ret = crate::row_bind::bind_returning(catalog, def, items, params)?;
            finalize_returning(&mut ret);
            Ok::<_, Error>(ret)
        })
        .transpose()?;
    Ok((out, checks, returning))
}

fn check_assign_literal(col_id: rizzdb_core::ColumnId, target: DataType, v: &Value) -> Result<()> {
    if *v == Value::Null || target.admits(v) {
        return Ok(());
    }
    if let Some(from) = DataType::of_literal(v)
        && DataType::can_coerce(from, target, rizzdb_core::CoercionContext::Assignment)
    {
        return Ok(());
    }
    Err(Error::TypeMismatch { column: col_id })
}

fn check_assign_expr(
    col_id: rizzdb_core::ColumnId,
    target: DataType,
    expr: &mut TypedExpr,
) -> Result<()> {
    if matches!(expr, TypedExpr::Literal(Value::Null, _)) {
        return Ok(());
    }
    if let TypedExpr::Literal(Value::Text(s), _) = expr
        && target != DataType::Text
    {
        let parsed = target.parse_assignment_value(s)?;
        *expr = TypedExpr::Literal(parsed, ExprType::Known(target));
        return Ok(());
    }
    if let Some(from) = expr.data_type()
        && !DataType::can_coerce(from, target, rizzdb_core::CoercionContext::Assignment)
    {
        return Err(Error::TypeMismatch { column: col_id });
    }
    Ok(())
}

fn finalize_returning(ret: &mut crate::row_bind::BoundReturning) {
    for item in &mut ret.items {
        if let crate::row_bind::ReturningItem::Expr(e) = item {
            finalize_expr(&mut e.expr, None);
        }
    }
}

/// A bare parameter assigned to a column of type `ty` takes that type when nothing else
/// typed it, as PostgreSQL infers it.
fn hint_param(e: &crate::parser::SqlExpr, ty: DataType, params: &mut [Option<DataType>]) {
    if let crate::parser::SqlExpr::Param(n) = e
        && let Some(p) = n.checked_sub(1).and_then(|i| params.get_mut(i))
    {
        p.get_or_insert(ty);
    }
}

/// The column default `sql`, bound as a constant.
fn bind_default(sql: &str) -> Result<crate::row_bind::BoundRowExpr> {
    crate::row_bind::BoundRowExpr::bind(
        &crate::parser::parse_sql_expr(sql)?,
        crate::row_bind::RowScope::Constant,
        crate::row_bind::RowClause {
            place: "in DEFAULT expression",
            params: false,
            subqueries: false,
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn bind_insert(
    parsed: &Parsed,
    catalog: &impl CatalogLookup,
    param_hints: &[Option<DataType>],
    table: &str,
    columns: Option<&[String]>,
    overriding: Option<crate::parser::OverridingKind>,
    source: &crate::parser::InsertSource,
    on_conflict: Option<&crate::parser::OnConflictClause>,
    returning: Option<&[crate::parser::SelectItem]>,
) -> Result<BoundStatement> {
    use crate::parser::{InsertSource, InsertValue, SqlExpr};
    let table_id = resolve_writable_table_id(catalog, table)?;
    let def = catalog.table_def(table_id)?;
    let slots: Vec<rizzdb_core::ColumnId> = match columns {
        None => def.live_columns().map(|(id, _)| id).collect(),
        Some(names) => {
            let mut ids = Vec::with_capacity(names.len());
            for name in names {
                let id = def
                    .live_column_named(name)
                    .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
                if ids.contains(&id) {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::DuplicateAlias,
                        message: format!("column {name:?} specified more than once in INSERT"),
                    });
                }
                ids.push(id);
            }
            ids
        }
    };
    let mut params = alloc_param_slots(parsed.param_count, param_hints)?;
    let values_clause = crate::row_bind::RowClause {
        place: "in VALUES expression",
        params: true,
        subqueries: true,
    };
    let constant = crate::row_bind::RowBinder::new(crate::row_bind::RowScope::Constant)?;
    let bind_all = |params: &mut Vec<Option<DataType>>| -> Result<Option<_>> {
        let source = match source {
            InsertSource::Values(rows) => {
                if let Some(first) = rows.first() {
                    let expected_len = first.len();
                    if rows.iter().any(|r| r.len() != expected_len) {
                        return Err(Error::InvalidQuery {
                            kind: rizzdb_core::QueryErrorKind::Syntax,
                            message: "VALUES lists must all be the same length".to_owned(),
                        });
                    }
                }
                let mut out = Vec::with_capacity(rows.len());
                for row in rows {
                    if row.len() > slots.len() || (columns.is_some() && row.len() != slots.len()) {
                        return Err(Error::InvalidQuery {
                            kind: rizzdb_core::QueryErrorKind::Syntax,
                            message: format!(
                                "INSERT expected {} values, got {}",
                                slots.len(),
                                row.len()
                            ),
                        });
                    }
                    let mut vals = Vec::with_capacity(row.len());
                    for (v, id) in row.iter().zip(&slots) {
                        let ty = def.columns[id.index()].data_type;
                        vals.push(match v {
                            InsertValue::Default => BoundAssign::Default(None),
                            InsertValue::DecimalText(text) => {
                                let v = match ty.parse_decimal_literal(text)? {
                                    Some(v) => v,
                                    None => finite_float(text)?.coerce_numeric_literal(ty)?,
                                };
                                check_assign_literal(*id, ty, &v)?;
                                BoundAssign::Literal(v)
                            }
                            InsertValue::Expr(SqlExpr::Literal(Value::Text(text)))
                                if ty != DataType::Text =>
                            {
                                BoundAssign::Literal(ty.parse_assignment_value(text)?)
                            }
                            // A literal the column takes as it is: nothing to bind or coerce.
                            InsertValue::Expr(SqlExpr::Literal(v))
                                if matches!(v, Value::Null) || ty.admits(v) =>
                            {
                                BoundAssign::Literal(v.clone())
                            }
                            InsertValue::Expr(e) => {
                                hint_param(e, ty, params);
                                let mut bound = constant.bind_inferring_with_catalog(
                                    catalog,
                                    e,
                                    values_clause,
                                    params,
                                )?;
                                finalize_expr(&mut bound.expr, Some(ty));
                                check_assign_expr(*id, ty, &mut bound.expr)?;
                                BoundAssign::Expr(bound)
                            }
                        });
                    }
                    out.push(vals);
                }
                BoundInsertSource::Values(out)
            }
            InsertSource::Select(sel) => {
                let target_types: Vec<DataType> = slots
                    .iter()
                    .map(|cid| def.columns[cid.index()].data_type)
                    .collect();
                crate::describe::hint_select_ast_params(sel, &target_types, params);
                let mut bound = bind_and_coerce_select(catalog, sel, BindMode::Strict, params)?;
                let got_cols = bound.output_schema.len();
                if got_cols > slots.len() {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: format!(
                            "INSERT has more expressions than target columns (expected {}, got {got_cols})",
                            slots.len()
                        ),
                    });
                }
                if columns.is_some() && got_cols < slots.len() {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: format!(
                            "INSERT has more target columns than expressions (expected {}, got {got_cols})",
                            slots.len()
                        ),
                    });
                }
                hint_select_insert_params(&mut bound, &slots, &def, params);
                finalize_select(&mut bound);
                BoundInsertSource::Select(Box::new(bound))
            }
        };
        let conflict = on_conflict
            .map(|oc| bind_on_conflict(catalog, &def, oc, params))
            .transpose()?;
        let returning = returning
            .map(|items| {
                let mut ret = crate::row_bind::bind_returning(catalog, &def, items, params)?;
                finalize_returning(&mut ret);
                Ok::<_, Error>(ret)
            })
            .transpose()?;
        Ok(Some((source, conflict, returning)))
    };
    let Some(mut bound) = bind_all(&mut params)? else {
        return Ok(BoundStatement::Other(parsed.kind()));
    };
    if !params.is_empty() {
        for p in &mut params {
            p.get_or_insert(DataType::Text);
        }
        let Some(again) = bind_all(&mut params)? else {
            return Ok(BoundStatement::Other(parsed.kind()));
        };
        bound = again;
    }
    let (mut source, on_conflict, returning) = bound;
    if let BoundInsertSource::Select(sel) = &mut source {
        if sel.output_schema.len() <= slots.len() {
            for (i, &col_id) in slots.iter().take(sel.output_schema.len()).enumerate() {
                let target_ty = def.columns[col_id.index()].data_type;
                if all_branches_untyped_insert_literal(sel, i) {
                    coerce_insert_select_col(sel, i, target_ty)?;
                    continue;
                }
                let src_ty = sel.output_schema[i].1;
                if !DataType::can_coerce(
                    src_ty,
                    target_ty,
                    rizzdb_core::CoercionContext::Assignment,
                ) {
                    return Err(Error::TypeMismatch { column: col_id });
                }
            }
        }
        check_final_types(sel)?;
    }
    let defaults = def
        .constraints
        .default_exprs
        .iter()
        .filter(|(id, _)| !def.is_dropped(**id))
        .map(|(id, sql)| Ok((*id, sql.clone(), bind_default(sql)?)))
        .collect::<Result<_>>()?;
    Ok(BoundStatement::Insert(Box::new(BoundInsert {
        table: table_id,
        checks: crate::row_bind::bind_checks(&def)?,
        def,
        slots,
        overriding,
        overridden_slots: Vec::new(),
        source,
        defaults,
        on_conflict,
        returning,
        params: params
            .into_iter()
            .map(|p| p.unwrap_or(DataType::Text))
            .collect(),
    })))
}

fn bind_on_conflict(
    catalog: &impl CatalogLookup,
    def: &rizzdb_core::TableDef,
    oc: &crate::parser::OnConflictClause,
    params: &mut [Option<DataType>],
) -> Result<BoundOnConflict> {
    use crate::parser::{ConflictAction, SqlExpr, SqlUpdateExpr};
    use crate::row_bind::{RowBinder, RowClause, RowScope};
    let target = match &oc.target_columns {
        None => None,
        Some(cols) => {
            if cols.is_empty() {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "ON CONFLICT column list cannot be empty".to_owned(),
                });
            }
            let mut ids = Vec::with_capacity(cols.len());
            for name in cols {
                let id = def
                    .live_column_named(name)
                    .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
                if ids.contains(&id) {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::DuplicateAlias,
                        message: format!(
                            "column {name:?} specified more than once in ON CONFLICT target"
                        ),
                    });
                }
                ids.push(id);
            }
            ids.sort();
            Some(ids)
        }
    };
    let ConflictAction::DoUpdate {
        assignments,
        filter,
    } = &oc.action
    else {
        return Ok(BoundOnConflict {
            target,
            update: None,
        });
    };
    let binder = RowBinder::new(RowScope::Conflict(def))?;
    let set = RowClause {
        place: "in ON CONFLICT DO UPDATE SET",
        params: true,
        subqueries: true,
    };
    let mut out: Vec<(rizzdb_core::ColumnId, BoundAssign)> = Vec::with_capacity(assignments.len());
    for (name, expr) in assignments {
        let id = def
            .live_column_named(name)
            .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
        if out.iter().any(|(prev, _)| *prev == id) {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!(
                    "column {name:?} assigned more than once in ON CONFLICT DO UPDATE"
                ),
            });
        }
        let ty = def.columns[id.index()].data_type;
        let assign = match expr {
            SqlUpdateExpr::Default => {
                BoundAssign::Default(match def.constraints.default_exprs.get(&id) {
                    Some(sql) => Some((sql.clone(), bind_default(sql)?)),
                    None => None,
                })
            }
            SqlUpdateExpr::DecimalLiteral(text) => {
                let v = match ty.parse_decimal_literal(text)? {
                    Some(v) => v,
                    None => finite_float(text)?.coerce_numeric_literal(ty)?,
                };
                check_assign_literal(id, ty, &v)?;
                BoundAssign::Literal(v)
            }
            SqlUpdateExpr::Expr(SqlExpr::Literal(Value::Text(text))) if ty != DataType::Text => {
                BoundAssign::Literal(ty.parse_assignment_value(text)?)
            }
            SqlUpdateExpr::Expr(SqlExpr::Literal(v)) => {
                check_assign_literal(id, ty, v)?;
                BoundAssign::Literal(v.clone())
            }
            SqlUpdateExpr::Expr(e) => {
                hint_param(e, ty, params);
                let mut bound = binder.bind_inferring_with_catalog(catalog, e, set, params)?;
                finalize_expr(&mut bound.expr, Some(ty));
                check_assign_expr(id, ty, &mut bound.expr)?;
                BoundAssign::Expr(bound)
            }
        };
        out.push((id, assign));
    }
    let filter = filter
        .as_ref()
        .map(|f| {
            hint_param(f, DataType::Bool, params);
            let mut bound = binder.bind_inferring_with_catalog(
                catalog,
                f,
                RowClause {
                    place: "in ON CONFLICT WHERE",
                    params: true,
                    subqueries: true,
                },
                params,
            )?;
            if let ExprType::Known(dt) = bound.expr.expr_type()
                && dt != DataType::Bool
            {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::DatatypeMismatch,
                    message: format!(
                        "ON CONFLICT WHERE condition must be boolean, found {:?}",
                        Some(dt)
                    ),
                });
            }
            finalize_expr(&mut bound.expr, Some(DataType::Bool));
            Ok::<_, Error>(bound)
        })
        .transpose()?;
    Ok(BoundOnConflict {
        target,
        update: Some((out, filter)),
    })
}

// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
fn hint_select_insert_params(
    bs: &mut BoundSelect,
    slots: &[rizzdb_core::ColumnId],
    def: &rizzdb_core::TableDef,
    params: &mut [Option<DataType>],
) {
    for (i, &col_id) in slots.iter().take(bs.projections.len()).enumerate() {
        let target_ty = def.columns[col_id.index()].data_type;
        if let TypedExpr::Param { index, ty } = &mut bs.projections[i].expr {
            if *index > 0
                && let Some(slot) = params.get_mut(*index - 1)
                && slot.is_none()
            {
                *slot = Some(target_ty);
            }
            if *ty == ExprType::Unknown {
                *ty = ExprType::Known(target_ty);
                bs.projections[i].data_type = target_ty;
                if let Some((_, dt)) = bs.output_schema.get_mut(i) {
                    *dt = target_ty;
                }
            }
        }
    }
    for ub in &mut bs.unions {
        hint_select_insert_params(&mut ub.select, slots, def, params);
    }
}

// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
fn all_branches_untyped_insert_literal(bs: &BoundSelect, col_idx: usize) -> bool {
    let here = bs
        .projections
        .get(col_idx)
        .is_some_and(|p| matches!(p.expr, TypedExpr::Literal(Value::Null | Value::Text(_), _)));
    here && bs
        .unions
        .iter()
        .all(|ub| all_branches_untyped_insert_literal(&ub.select, col_idx))
}

// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
fn coerce_insert_select_col(
    bs: &mut BoundSelect,
    col_idx: usize,
    target_ty: DataType,
) -> Result<()> {
    if let Some(proj) = bs.projections.get_mut(col_idx) {
        if matches!(proj.expr, TypedExpr::Literal(Value::Null, _)) {
            proj.expr = TypedExpr::Literal(Value::Null, ExprType::Known(target_ty));
            proj.data_type = target_ty;
        } else if let TypedExpr::Literal(Value::Text(s), _) = &proj.expr
            && target_ty != DataType::Text
        {
            let parsed = target_ty.parse_assignment_value(s)?;
            proj.expr = TypedExpr::Literal(parsed, ExprType::Known(target_ty));
            proj.data_type = target_ty;
        }
    }
    if let Some((_, dt)) = bs.output_schema.get_mut(col_idx) {
        *dt = target_ty;
    }
    for ub in &mut bs.unions {
        coerce_insert_select_col(&mut ub.select, col_idx, target_ty)?;
    }
    Ok(())
}

/// The float of the decimal literal `text`, which must be finite.
fn finite_float(text: &str) -> Result<Value> {
    let f: f64 = text.parse().map_err(|_| Error::InvalidValue {
        message: format!("invalid float literal {text:?}"),
    })?;
    if !f.is_finite() {
        return Err(Error::InvalidValue {
            message: format!("float literal {text:?} is not finite"),
        });
    }
    Ok(Value::float(f))
}

/// Gives each untyped `NULL` the type its context expects (`Text` where nothing does), as
/// PostgreSQL resolves an `unknown` constant, and the node above it the type that follows.
// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
fn finalize_select(bs: &mut BoundSelect) {
    for cte in &mut bs.ctes {
        finalize_select(&mut cte.query);
        if let Some(rec) = &mut cte.recursive_term {
            finalize_select(rec);
        }
    }
    if let Some(from) = &mut bs.from {
        finalize_from(from);
    }
    for j in &mut bs.joins {
        finalize_from(&mut j.right);
        if let Some(on) = &mut j.on {
            finalize_expr(on, Some(DataType::Bool));
        }
    }
    for e in bs.filter.iter_mut().chain(bs.having.iter_mut()) {
        finalize_expr(e, Some(DataType::Bool));
    }
    for e in &mut bs.group_by {
        finalize_expr(e, None);
    }
    for p in &mut bs.projections {
        finalize_expr(&mut p.expr, Some(p.data_type));
        // A `UNION` arm's decimal of the column's scale but a lower precision is uncast (its
        // values are the column's): the cast makes the node's type the column's.
        if let Some(dt) = p.expr.data_type()
            && dt != p.data_type
            && dt.is_decimal()
            && p.data_type.is_decimal()
            && dt.decimal_scale_ge(p.data_type)
            && p.data_type.decimal_scale_ge(dt)
        {
            let expr =
                core::mem::replace(&mut p.expr, TypedExpr::Literal(Value::Null, ExprType::Null));
            p.expr = TypedExpr::Cast {
                expr: Box::new(expr),
                target: rizzdb_core::CastTarget::scalar(p.data_type),
            };
        }
    }
    for o in &mut bs.order_by {
        if let BoundOrderTarget::Expr(e) = &mut o.target {
            finalize_expr(e, None);
        }
    }
    for e in bs.limit_expr.iter_mut().chain(bs.offset_expr.iter_mut()) {
        finalize_expr(e, Some(DataType::Int64));
    }
    for u in &mut bs.unions {
        finalize_select(&mut u.select);
    }
}

// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
fn finalize_from(from: &mut BoundFrom) {
    match from {
        BoundFrom::Subquery { query, .. } => finalize_select(query),
        BoundFrom::TableFunc { args, .. } => {
            for a in args {
                finalize_expr(a, None);
            }
        }
        BoundFrom::Table { .. } | BoundFrom::CteRef { .. } | BoundFrom::Virtual { .. } => {}
    }
}

/// The type a node's context gives an untyped operand: the other side of a comparison or an
/// arithmetic operator, the result of a `CASE` branch or a `COALESCE`-like argument.
// recursion-bounded: bound TypedExpr height is bounded by parser Limit::TreeDepth / binder DepthBudget
fn finalize_expr(e: &mut TypedExpr, expected: Option<DataType>) {
    match e {
        TypedExpr::Literal(Value::Null, ty) if ty.as_data_type().is_none() => {
            *ty = ExprType::Known(expected.unwrap_or(DataType::Text));
        }
        TypedExpr::Cmp { lhs, rhs, .. } => {
            finalize_expr(lhs, rhs.data_type());
            finalize_expr(rhs, lhs.data_type());
        }
        TypedExpr::BinOp { lhs, rhs, ty, .. } => {
            let hint = ty.as_data_type().or(expected);
            finalize_expr(lhs, rhs.data_type().or(hint));
            finalize_expr(rhs, lhs.data_type().or(hint));
            if ty.as_data_type().is_none() {
                let dt = lhs
                    .data_type()
                    .or_else(|| rhs.data_type())
                    .or(expected)
                    .unwrap_or(DataType::Text);
                *ty = ExprType::Known(dt);
            }
        }
        TypedExpr::Case {
            operand,
            branches,
            else_expr,
            ty,
        } => {
            let result = ty.as_data_type().or(expected);
            let when = match operand {
                Some(o) => {
                    finalize_expr(o, None);
                    o.data_type()
                }
                None => Some(DataType::Bool),
            };
            for (w, t) in branches.iter_mut() {
                finalize_expr(w, when);
                finalize_expr(t, result);
            }
            if let Some(el) = else_expr {
                finalize_expr(el, result);
            }
            if ty.as_data_type().is_none() {
                let dt = result
                    .or_else(|| branches.iter().find_map(|(_, t)| t.data_type()))
                    .or_else(|| else_expr.as_deref().and_then(TypedExpr::data_type))
                    .unwrap_or(DataType::Text);
                *ty = ExprType::Known(dt);
            }
        }
        TypedExpr::Func { name, args, ty }
            if matches!(name.as_str(), "COALESCE" | "NULLIF" | "GREATEST" | "LEAST") =>
        {
            let result = ty.as_data_type().or(expected);
            for a in args.iter_mut() {
                finalize_expr(a, result);
            }
            if ty.as_data_type().is_none() {
                let dt = result
                    .or_else(|| args.iter().find_map(TypedExpr::data_type))
                    .unwrap_or(DataType::Text);
                *ty = ExprType::Known(dt);
            }
        }
        TypedExpr::Func { args, ty, .. } => {
            let arg0_hint = if ty.as_data_type().is_none() {
                expected
            } else {
                None
            };
            for (i, a) in args.iter_mut().enumerate() {
                finalize_expr(a, if i == 0 { arg0_hint } else { None });
            }
            if ty.as_data_type().is_none() {
                let dt = expected
                    .or_else(|| args.first().and_then(TypedExpr::data_type))
                    .unwrap_or(DataType::Text);
                *ty = ExprType::Known(dt);
            }
        }
        TypedExpr::Window {
            args,
            filter,
            over,
            ty,
            ..
        } => {
            let arg0_hint = if ty.as_data_type().is_none() {
                expected
            } else {
                None
            };
            for (i, a) in args.iter_mut().enumerate() {
                finalize_expr(a, if i == 0 { arg0_hint } else { None });
            }
            if let Some(flt) = filter {
                finalize_expr(flt, Some(DataType::Bool));
            }
            for p in &mut over.partition_by {
                finalize_expr(p, None);
            }
            for o in &mut over.order_by {
                finalize_expr(&mut o.expr, None);
            }
            if let Some(frame) = &mut over.frame {
                for b in [&mut frame.start, &mut frame.end] {
                    match b {
                        crate::WindowFrameBound::Preceding(be)
                        | crate::WindowFrameBound::Following(be) => {
                            finalize_expr(be, None);
                        }
                        _ => {}
                    }
                }
            }
            if ty.as_data_type().is_none() {
                let dt = expected
                    .or_else(|| args.first().and_then(TypedExpr::data_type))
                    .unwrap_or(DataType::Text);
                *ty = ExprType::Known(dt);
            }
        }
        TypedExpr::Neg { expr, ty } => {
            finalize_expr(expr, expected);
            if ty.as_data_type().is_none() {
                *ty = expr.expr_type();
            }
        }
        TypedExpr::Exists { subquery, .. } => {
            finalize_select(subquery);
        }
        TypedExpr::ArraySubquery { subquery, ty } => {
            finalize_select(subquery);
            if let Some((_, col_dt)) = subquery.output_schema.first()
                && let Some(arr_dt) = DataType::array_of(*col_dt)
            {
                *ty = arr_dt;
            }
        }
        TypedExpr::InSubquery { expr, subquery, .. } => {
            finalize_select(subquery);
            let col = subquery.output_schema.first().map(|(_, dt)| *dt);
            finalize_expr(expr, col);
        }
        TypedExpr::ScalarSubquery { subquery, ty } => {
            finalize_select(subquery);
            if ty.as_data_type().is_none() {
                let col = subquery.output_schema.first().map(|(_, dt)| *dt);
                *ty = ExprType::Known(col.or(expected).unwrap_or(DataType::Text));
            }
        }
        _ => e.for_each_child_mut(|c| finalize_expr(c, None)),
    }
}

/// Checks that every expression of `bs` has a concrete type and every output column the type
/// of the expression that produces it.
// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
pub fn check_final_types(bs: &BoundSelect) -> Result<()> {
    for cte in &bs.ctes {
        check_final_types(&cte.query)?;
        if let Some(rec) = &cte.recursive_term {
            check_final_types(rec)?;
        }
    }
    for from in bs.from.iter().chain(bs.joins.iter().map(|j| &j.right)) {
        match from {
            BoundFrom::Subquery { query, .. } => check_final_types(query)?,
            BoundFrom::TableFunc { args, .. } => args.iter().try_for_each(check_expr)?,
            BoundFrom::Table { .. } | BoundFrom::CteRef { .. } | BoundFrom::Virtual { .. } => {}
        }
    }
    let exprs = bs
        .joins
        .iter()
        .filter_map(|j| j.on.as_ref())
        .chain(&bs.filter)
        .chain(&bs.group_by)
        .chain(&bs.having)
        .chain(bs.projections.iter().map(|p| &p.expr))
        .chain(bs.order_by.iter().filter_map(|o| match &o.target {
            BoundOrderTarget::Expr(e) => Some(e),
            BoundOrderTarget::OutputSlot(_) => None,
        }))
        .chain(&bs.limit_expr)
        .chain(&bs.offset_expr);
    for e in exprs {
        check_expr(e)?;
    }
    for p in &bs.projections {
        let produced = p.expr.data_type();
        if produced != Some(p.data_type) {
            return Err(untyped(format!(
                "output column {:?}: described as {:?}, its expression produces {produced:?}",
                p.name, p.data_type
            )));
        }
    }
    for u in &bs.unions {
        check_final_types(&u.select)?;
    }
    Ok(())
}

// recursion-bounded: bound TypedExpr height is bounded by parser Limit::TreeDepth / binder DepthBudget
fn check_expr(e: &TypedExpr) -> Result<()> {
    match e {
        TypedExpr::Exists { subquery, .. }
        | TypedExpr::InSubquery { subquery, .. }
        | TypedExpr::ScalarSubquery { subquery, .. }
        | TypedExpr::ArraySubquery { subquery, .. } => check_final_types(subquery)?,
        _ => {}
    }
    if e.data_type().is_none() {
        return Err(untyped(format!(
            "could not determine the type of {}",
            describe_node(e)
        )));
    }
    let mut res = Ok(());
    e.for_each_child(|c| {
        if res.is_ok() {
            res = check_expr(c);
        }
    });
    res
}

fn describe_node(e: &TypedExpr) -> String {
    match e {
        TypedExpr::UnresolvedColumn(c) => format!("column {:?}", c.column),
        TypedExpr::Literal(v, _) => format!("constant {v:?}"),
        TypedExpr::Param { index, .. } => format!("parameter ${index}"),
        TypedExpr::Func { name, .. } => format!("function {name}"),
        TypedExpr::Case { .. } => "CASE".to_owned(),
        TypedExpr::BinOp { op, .. } => format!("operator {op:?}"),
        TypedExpr::Neg { .. } => "negation".to_owned(),
        TypedExpr::ScalarSubquery { .. } => "scalar subquery".to_owned(),
        other => format!("{other:?}").chars().take(80).collect(),
    }
}

fn untyped(message: String) -> Error {
    Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message,
    }
}

// recursion-bounded: parsed SelectStmt nesting is bounded by parser Limit::ExprDepth / DepthBudget
fn select_has_locking(s: &crate::parser::SelectStmt) -> bool {
    if !s.locking.is_empty() {
        return true;
    }
    if s.ctes.iter().any(|c| select_has_locking(&c.query)) {
        return true;
    }
    if s.from.as_ref().is_some_and(table_ref_has_locking) {
        return true;
    }
    if s.joins
        .iter()
        .any(|j| table_ref_has_locking(&j.table) || j.on.as_ref().is_some_and(expr_has_locking))
    {
        return true;
    }
    if s.items.iter().any(|item| match item {
        crate::parser::SelectItem::Expr { expr, .. } => expr_has_locking(expr),
        _ => false,
    }) {
        return true;
    }
    if s.filter.as_ref().is_some_and(expr_has_locking)
        || s.group_by.iter().any(expr_has_locking)
        || s.having.as_ref().is_some_and(expr_has_locking)
        || s.windows.iter().any(|(_, w)| window_spec_has_locking(w))
        || s.order_by.iter().any(|o| match &o.target {
            crate::parser::OrderTarget::Expr(e) => expr_has_locking(e),
            _ => false,
        })
        || s.limit_expr.as_deref().is_some_and(expr_has_locking)
        || s.offset_expr.as_deref().is_some_and(expr_has_locking)
    {
        return true;
    }
    s.unions.iter().any(|(_, _, arm)| select_has_locking(arm))
}

fn table_ref_has_locking(tr: &crate::parser::TableRef) -> bool {
    tr.subquery.as_deref().is_some_and(select_has_locking)
        || tr
            .table_func
            .as_ref()
            .is_some_and(|(_, args)| args.iter().any(expr_has_locking))
}

// recursion-bounded: parsed SqlWindowSpec nesting is bounded by parser Limit::ExprDepth / DepthBudget
fn window_spec_has_locking(w: &crate::parser::SqlWindowSpec) -> bool {
    w.partition_by.iter().any(expr_has_locking)
        || w.order_by.iter().any(|(e, _)| expr_has_locking(e))
        || w.frame.as_ref().is_some_and(|f| {
            let bound = |b: &crate::parser::SqlWindowFrameBound| match b {
                crate::parser::SqlWindowFrameBound::Preceding(e)
                | crate::parser::SqlWindowFrameBound::Following(e) => expr_has_locking(e),
                _ => false,
            };
            bound(&f.start) || bound(&f.end)
        })
}

// recursion-bounded: parsed SqlExpr height is bounded by parser Limit::TreeDepth / DepthBudget
fn expr_has_locking(e: &crate::parser::SqlExpr) -> bool {
    use crate::parser::{SqlExpr, SqlWindowOver};
    match e {
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_) => false,
        SqlExpr::Agg {
            arg,
            delim,
            filter,
            order_by,
            ..
        } => {
            arg.as_deref().is_some_and(expr_has_locking)
                || delim.as_deref().is_some_and(expr_has_locking)
                || filter.as_deref().is_some_and(expr_has_locking)
                || order_by
                    .as_deref()
                    .is_some_and(|obs| obs.iter().any(|(e, _)| expr_has_locking(e)))
        }
        SqlExpr::Window(w) => {
            w.args.iter().any(expr_has_locking)
                || w.filter.as_deref().is_some_and(expr_has_locking)
                || match &w.over {
                    SqlWindowOver::Named(_) => false,
                    SqlWindowOver::Inline(spec) => window_spec_has_locking(spec),
                }
        }
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => expr_has_locking(a) || expr_has_locking(b),
        SqlExpr::Not(x) | SqlExpr::IsNull(x) | SqlExpr::Neg(x) | SqlExpr::Cast { expr: x, .. } => {
            expr_has_locking(x)
        }
        SqlExpr::Like { expr, pattern, .. } => expr_has_locking(expr) || expr_has_locking(pattern),
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_has_locking)
                || branches
                    .iter()
                    .any(|(w, t)| expr_has_locking(w) || expr_has_locking(t))
                || else_expr.as_deref().is_some_and(expr_has_locking)
        }
        SqlExpr::Func { args, .. } => args.iter().any(expr_has_locking),
        SqlExpr::InSubquery { expr, subquery, .. } => {
            expr_has_locking(expr) || select_has_locking(subquery)
        }
        SqlExpr::Exists { subquery, .. }
        | SqlExpr::ScalarSubquery(subquery)
        | SqlExpr::ArraySubquery(subquery) => select_has_locking(subquery),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::sync::Arc;
    use rizzdb_core::{ColumnDef, ColumnId, TableDef, TableId, TableStorage};

    /// One table `t(id Int64, price Decimal(10, 2), tag Text)`.
    struct OneTable(Arc<TableDef>);

    impl OneTable {
        fn new() -> Self {
            let col = |name: &str, data_type| ColumnDef {
                name: name.to_owned(),
                data_type,
                nullable: true,
            };
            Self(Arc::new(TableDef {
                id: TableId::new(1),
                name: "t".to_owned(),
                columns: vec![
                    col("id", DataType::Int64),
                    col("price", DataType::decimal(10, 2).unwrap()),
                    col("tag", DataType::Text),
                ],
                primary_key: vec![ColumnId::ZERO],
                primary_key_index: None,
                storage: TableStorage::Lsm,
                evolution: Default::default(),
                constraints: Default::default(),
            }))
        }
    }

    impl CatalogLookup for OneTable {
        fn table_id(&self, name: &str) -> Result<TableId> {
            if name == "t" {
                Ok(TableId::new(1))
            } else {
                Err(Error::UnknownTableName {
                    name: name.to_owned(),
                })
            }
        }
        fn table_def(&self, _: TableId) -> Result<Arc<TableDef>> {
            Ok(self.0.clone())
        }
    }

    fn query(sql: &str, hints: &[Option<DataType>]) -> Result<BoundQuery> {
        match bind(&parse(sql)?, &OneTable::new(), hints)? {
            BoundStatement::Query(q) => Ok(*q),
            other => panic!("{sql}: bound as {other:?}"),
        }
    }

    fn types(q: &BoundQuery) -> Vec<DataType> {
        q.columns.iter().map(|(_, dt)| *dt).collect()
    }

    fn params_of(e: &TypedExpr, out: &mut Vec<(usize, ExprType)>) {
        if let TypedExpr::Param { index, ty } = e {
            out.push((*index, *ty));
        }
        e.for_each_child(|c| params_of(c, out));
    }

    #[test]
    fn parameters_stay_param_nodes_typed_by_their_context() {
        let q = query("SELECT id + $2, $1 FROM t WHERE tag = $1 AND id > $2", &[]).unwrap();
        assert_eq!(q.params, vec![DataType::Text, DataType::Int64]);
        assert_eq!(types(&q), vec![DataType::Int64, DataType::Text]);
        let mut seen = Vec::new();
        for p in &q.select.projections {
            params_of(&p.expr, &mut seen);
        }
        params_of(q.select.filter.as_ref().unwrap(), &mut seen);
        // Every occurrence, the first one in the select list too, carries its final type.
        assert_eq!(seen.len(), 4);
        for (index, ty) in seen {
            assert_eq!(ty, ExprType::Known(q.params[index - 1]), "${index}");
        }
    }

    #[test]
    fn declared_parameter_types_win_and_untyped_ones_are_text() {
        let q = query("SELECT $1, $2", &[Some(DataType::Float64)]).unwrap();
        assert_eq!(q.params, vec![DataType::Float64, DataType::Text]);
        assert_eq!(types(&q), vec![DataType::Float64, DataType::Text]);
        let q = query("SELECT * FROM t WHERE id IN ($1, $2)", &[]).unwrap();
        assert_eq!(q.params, vec![DataType::Int64, DataType::Int64]);
    }

    #[test]
    fn untyped_nulls_take_their_context_type() {
        let q = query(
            "SELECT CASE WHEN id > 0 THEN price ELSE NULL END, COALESCE(NULL, id), NULL = tag FROM t",
            &[],
        )
        .unwrap();
        let ten_two = DataType::decimal(10, 2).unwrap();
        assert_eq!(types(&q), vec![ten_two, DataType::Int64, DataType::Bool]);
        check_final_types(&q.select).unwrap();
    }

    #[test]
    fn union_arms_have_the_column_type() {
        let q = query("SELECT 1 UNION SELECT 1.0", &[]).unwrap();
        for arm in core::iter::once(&q.select).chain(q.select.unions.iter().map(|u| &u.select)) {
            assert_eq!(arm.projections[0].expr.data_type(), Some(q.columns[0].1));
        }
    }

    #[test]
    fn a_node_left_untyped_is_a_bind_error() {
        let mut q = query("SELECT id FROM t", &[]).unwrap();
        q.select.projections[0].expr = TypedExpr::Param {
            index: 1,
            ty: ExprType::Unknown,
        };
        let e = check_final_types(&q.select).unwrap_err().to_string();
        assert!(
            e.contains("could not determine the type of parameter $1"),
            "{e}"
        );
    }

    #[test]
    fn kinds_and_param_counts() {
        let p = parse("UPDATE t SET tag = $3 WHERE id = $1 RETURNING id").unwrap();
        assert_eq!(
            (p.kind(), p.param_count(), p.returns_rows()),
            (StatementKind::Update, 3, true)
        );
        let p = parse("ROLLBACK TO SAVEPOINT a").unwrap();
        assert_eq!(p.kind(), StatementKind::RollbackToSavepoint("a".to_owned()));
        assert!(matches!(
            bind(&parse("BEGIN").unwrap(), &OneTable::new(), &[]).unwrap(),
            BoundStatement::Other(StatementKind::Begin)
        ));
    }

    #[test]
    fn is_locking_select_detects_nested_and_explain_analyze() {
        assert!(!parse("SELECT id FROM t").unwrap().is_locking_select());
        assert!(
            parse("SELECT id FROM t WHERE id = 1 FOR UPDATE")
                .unwrap()
                .is_locking_select()
        );
        assert!(
            parse("WITH c AS (SELECT id FROM t WHERE id = 1 FOR UPDATE) SELECT * FROM c")
                .unwrap()
                .is_locking_select()
        );
        assert!(
            parse("SELECT * FROM (SELECT id FROM t WHERE id = 1 FOR SHARE) s")
                .unwrap()
                .is_locking_select()
        );
        assert!(
            parse("SELECT id FROM t WHERE id IN (SELECT id FROM t WHERE id = 1 FOR UPDATE)")
                .unwrap()
                .is_locking_select()
        );
        assert!(
            parse("EXPLAIN ANALYZE SELECT id FROM t WHERE id = 1 FOR UPDATE")
                .unwrap()
                .is_locking_select()
        );
        assert!(
            !parse("EXPLAIN SELECT id FROM t WHERE id = 1 FOR UPDATE")
                .unwrap()
                .is_locking_select()
        );
    }

    #[test]
    fn describe_matches_bind_differential_oracle_and_coercion_idempotence() {
        struct TableAndView {
            base: OneTable,
            view: Arc<rizzdb_core::ViewDef>,
        }
        impl CatalogLookup for TableAndView {
            fn table_id(&self, name: &str) -> Result<TableId> {
                self.base.table_id(name)
            }
            fn table_def(&self, table: TableId) -> Result<Arc<TableDef>> {
                self.base.table_def(table)
            }
            fn resolve_relation(&self, name: &str) -> Result<crate::ResolvedRelation> {
                if name == "v" {
                    return Ok(crate::ResolvedRelation::View {
                        def: self.view.clone(),
                        schema: "public".to_owned(),
                    });
                }
                self.base.resolve_relation(name)
            }
        }
        let cat = TableAndView {
            base: OneTable::new(),
            view: Arc::new(rizzdb_core::ViewDef {
                name: "v".to_owned(),
                sql: "SELECT id, CASE WHEN id > 0 THEN 1 ELSE 1.5 END AS c, COALESCE(1, 2.5) AS d FROM t"
                    .to_owned(),
                columns: Vec::new(),
                deps: Vec::new(),
            }),
        };

        let cases: &[(&str, &[Option<DataType>])] = &[
            // Valid queries, views, CTEs, subqueries, and DML.
            ("SELECT id, price, tag FROM t WHERE id = $1", &[]),
            ("SELECT * FROM v WHERE c > $1", &[]),
            (
                "WITH c AS (SELECT id, CASE WHEN id > 0 THEN 1 ELSE 1.5 END AS x FROM t) SELECT * FROM c",
                &[],
            ),
            ("SELECT id FROM t WHERE id IN (SELECT id FROM v)", &[]),
            (
                "SELECT (SELECT c FROM v LIMIT 1) AS x, ARRAY(SELECT id FROM t) AS a",
                &[],
            ),
            ("SELECT 1 UNION SELECT 1.5", &[]),
            ("SELECT true IN (1 = 1, 2 = 3)", &[]),
            (
                "SELECT true IS UNKNOWN, NULL IS NOT UNKNOWN, $1 IS UNKNOWN",
                &[],
            ),
            (
                "SELECT 1 = ANY(ARRAY[]::int[]), 1 = ALL(ARRAY[]::int[])",
                &[],
            ),
            (
                "INSERT INTO t (id, price, tag) VALUES ($1, $2, $3) RETURNING id, NULL AS n",
                &[],
            ),
            (
                "INSERT INTO t (id, tag) SELECT $1, $2 FROM t RETURNING *",
                &[],
            ),
            (
                "INSERT INTO t (id, tag) VALUES ($1, $2) ON CONFLICT (id) DO UPDATE SET tag = EXCLUDED.tag WHERE t.id = $3 RETURNING id, NULL",
                &[],
            ),
            (
                "UPDATE t SET tag = $1, price = $2 WHERE id = $3 RETURNING id, NULL AS empty_col",
                &[],
            ),
            ("DELETE FROM t WHERE id = $1 RETURNING tag, NULL", &[]),
            ("INSERT INTO t (id) VALUES ($1)", &[Some(DataType::Int64)]),
            // Invalid queries and DML that both `describe` and `bind` must reject identically.
            ("INSERT INTO v VALUES (1, 1.0, 'a')", &[]),
            ("UPDATE v SET id = 2", &[]),
            ("DELETE FROM v WHERE id = 1", &[]),
            ("INSERT INTO t (id) VALUES (1, 2)", &[]),
            ("INSERT INTO t (id, price) VALUES (1, 'not-a-number')", &[]),
            (
                "INSERT INTO t (id, tag) VALUES (1, 'a') ON CONFLICT (id) DO UPDATE SET tag = missing_col",
                &[],
            ),
            ("UPDATE t SET id = 1, id = 2", &[]),
            ("UPDATE t SET id = 'not-an-int'", &[]),
            ("UPDATE t SET tag = 'a' WHERE missing_col = 1", &[]),
            ("UPDATE t SET tag = 'a' WHERE id", &[]),
            ("DELETE FROM t WHERE missing_col = 1", &[]),
            ("DELETE FROM t WHERE id", &[]),
            ("SELECT SUM(tag) FROM t", &[]),
            ("SELECT AVG(tag) FROM t", &[]),
            ("SELECT SUM(tag) OVER () FROM t", &[]),
            ("SELECT id FROM t GROUP BY id ORDER BY SUM(tag)", &[]),
            ("SELECT 1 IS UNKNOWN", &[]),
            ("SELECT id IS NOT UNKNOWN FROM t", &[]),
            ("SELECT 1 = ANY(ARRAY[]::text[])", &[]),
            ("SELECT 'a'::text = ALL(ARRAY[]::int[])", &[]),
        ];

        for &(sql, hints) in cases {
            let parsed = parse(sql).unwrap_or_else(|e| panic!("parse failed for {sql}: {e}"));
            let desc = crate::describe::describe(&cat, &parsed, hints);
            let bound = bind(&parsed, &cat, hints);
            assert_eq!(
                desc.is_ok(),
                bound.is_ok(),
                "describe/bind ok mismatch for {sql}: desc={desc:?}, bound={bound:?}"
            );
            if let (Ok(d), Ok(b)) = (desc, bound) {
                let (b_params, b_cols) = match b {
                    BoundStatement::Query(q) => {
                        // Prove `coerce_select_local` inside `bind_select` matches full recursive
                        // `TypeCoercer::coerce_select` bit-for-bit.
                        assert_eq!(
                            crate::TypeCoercer::coerce_select(q.select.clone()),
                            q.select,
                            "bind_select left uncoerced IR for {sql}"
                        );
                        (q.params, Some(q.columns))
                    }
                    BoundStatement::Insert(ins) => (ins.params, ins.returning.map(|r| r.columns)),
                    BoundStatement::Update(upd) => (upd.params, upd.returning.map(|r| r.columns)),
                    BoundStatement::Delete(del) => (del.params, del.returning.map(|r| r.columns)),
                    BoundStatement::Other(_) => (Vec::new(), None),
                };
                let expected_params: Vec<Option<DataType>> = b_params
                    .into_iter()
                    .take(parsed.param_count())
                    .map(Some)
                    .collect();
                assert_eq!(
                    d.param_types, expected_params,
                    "param_types mismatch: {sql}"
                );
                assert_eq!(d.columns, b_cols, "columns mismatch: {sql}");
            }
        }

        // Verify AST byte estimation accounts for WINDOW clauses, frame offsets, and FOR UPDATE OF.
        let base_bytes = parse("SELECT id FROM t").unwrap().estimated_bytes();
        let with_win = parse(
            "SELECT SUM(id) OVER w FROM t WINDOW w AS (PARTITION BY tag ORDER BY id ROWS BETWEEN 10 PRECEDING AND 20 FOLLOWING) FOR UPDATE OF t",
        )
        .unwrap()
        .estimated_bytes();
        assert!(
            with_win > base_bytes + 64,
            "base={base_bytes} with_win={with_win}"
        );

        // Verify dollar-quote tag cap (`Limit::IdentBytes`) in both scanner and lexer.
        let ok_tag = "a".repeat(Limit::IdentBytes.max());
        let ok_sql = format!("SELECT ${ok_tag}$hi${ok_tag}$");
        assert!(crate::scanner::split_sql_statements(&ok_sql, 8).is_ok());
        assert!(parse(&ok_sql).is_ok());
        let over_tag = "a".repeat(Limit::IdentBytes.max() + 1);
        let over_sql = format!("SELECT ${over_tag}$hi${over_tag}$");
        assert!(crate::scanner::split_sql_statements(&over_sql, 8).is_err());
        assert!(parse(&over_sql).is_err());
    }

    #[test]
    fn verify_invariants_nested_correlated_ctes_derived_and_virtual_scopes() {
        let cat = OneTable::new();

        // Grandparent `g` (1 column) -> parent `o` (`t`, 3 columns: id, price, tag) -> child `s`
        // with a derived table referencing `o.tag` (depth=2, slot=2) and a CTE referencing `o.tag`.
        for sql in [
            "SELECT g.id, (SELECT (SELECT sub.v FROM (SELECT o.tag AS v) sub) FROM t o WHERE o.id = g.id) FROM (SELECT id FROM t) g",
            "SELECT g.id, (SELECT (WITH cte AS (SELECT o.tag AS v) SELECT v FROM cte) FROM t o WHERE o.id = g.id) FROM (SELECT id FROM t) g",
        ] {
            let parsed = parse(sql).unwrap();
            let BoundStatement::Query(bq) = bind(&parsed, &cat, &[]).unwrap() else {
                panic!("expected Query for {sql}");
            };
            bq.select
                .verify_invariants()
                .unwrap_or_else(|e| panic!("verify_invariants failed on valid SQL {sql}: {e:?}"));
        }

        // Virtual outer scope must push `None` rather than shifting ancestor depth indices when
        // an inner subquery references `o.tag` (depth=2, slot=2) across a `BoundFrom::Virtual`.
        let virtual_sql = "SELECT o.tag, (SELECT (SELECT o.tag) FROM t v LIMIT 1) FROM t o";
        let parsed_v = parse(virtual_sql).unwrap();
        let BoundStatement::Query(mut bq_v) = bind(&parsed_v, &cat, &[]).unwrap() else {
            panic!("expected Query");
        };
        if let TypedExpr::ScalarSubquery { subquery, .. } = &mut bq_v.select.projections[1].expr {
            subquery.from = Some(crate::BoundFrom::Virtual {
                name: "virt".to_owned(),
                qualifier: "v".to_owned(),
                columns: Vec::new(),
            });
        }
        bq_v.select
            .verify_invariants()
            .expect("virtual outer scope must preserve ancestor depth alignment");
        // Verify an out-of-bounds grandparent slot (depth=2, slot=99) across the virtual scope
        // is still caught (proving depth alignment did not shift or drop the grandparent).
        if let TypedExpr::ScalarSubquery { subquery, .. } = &mut bq_v.select.projections[1].expr
            && let TypedExpr::ScalarSubquery {
                subquery: inner, ..
            } = &mut subquery.projections[0].expr
        {
            inner.projections[0].expr = TypedExpr::Column(crate::ColumnBinding {
                scope: crate::ScopeId(0),
                slot: crate::SlotId(99),
                depth: 2,
                data_type: DataType::Text,
            });
        }
        assert!(
            bq_v.select.verify_invariants().is_err(),
            "out-of-bounds depth-2 ref across virtual outer scope must fail"
        );

        // An illegal depth-1 column ref inside a derived subquery (targeting its own parent's
        // empty FROM scope) must be rejected by verify_invariants.
        let parsed_bad = parse("SELECT sub.v FROM (SELECT 1 AS v) sub").unwrap();
        let BoundStatement::Query(mut bq_bad) = bind(&parsed_bad, &cat, &[]).unwrap() else {
            panic!("expected Query");
        };
        if let Some(crate::BoundFrom::Subquery { query, .. }) = &mut bq_bad.select.from {
            query.projections[0].expr = TypedExpr::Column(crate::ColumnBinding {
                scope: crate::ScopeId(0),
                slot: crate::SlotId(0),
                depth: 1,
                data_type: DataType::Int64,
            });
        }
        assert!(
            bq_bad.select.verify_invariants().is_err(),
            "depth-1 ref from derived FROM subquery into parent's own empty scope must fail"
        );

        // A top-level query with a dangling depth-1 column ref must fail verify_invariants.
        let parsed_top = parse("SELECT id FROM t").unwrap();
        let BoundStatement::Query(mut bq_top) = bind(&parsed_top, &cat, &[]).unwrap() else {
            panic!("expected Query");
        };
        bq_top.select.projections[0].expr = TypedExpr::Column(crate::ColumnBinding {
            scope: crate::ScopeId(0),
            slot: crate::SlotId(0),
            depth: 1,
            data_type: DataType::Int64,
        });
        assert!(
            bq_top.select.verify_invariants().is_err(),
            "dangling depth-1 ref in top-level query must fail verify_invariants"
        );

        // A TableFunc argument referencing depth-0 slot 0 must fail verify_invariants.
        let parsed_tf = parse("SELECT id FROM t").unwrap();
        let BoundStatement::Query(mut bq_tf) = bind(&parsed_tf, &cat, &[]).unwrap() else {
            panic!("expected Query");
        };
        bq_tf.select.from = Some(crate::BoundFrom::TableFunc {
            name: "generate_series".to_owned(),
            args: vec![TypedExpr::Column(crate::ColumnBinding {
                scope: crate::ScopeId(0),
                slot: crate::SlotId(0),
                depth: 0,
                data_type: DataType::Int64,
            })],
            qualifier: "gs".to_owned(),
            columns: vec![("generate_series".to_owned(), DataType::Int64)],
            with_ordinality: false,
        });
        assert!(
            bq_tf.select.verify_invariants().is_err(),
            "depth-0 ref inside BoundFrom::TableFunc args must fail verify_invariants"
        );

        // Correlated GROUP BY on outer column (depth=1, slot=0) must NOT satisfy an ungrouped
        // local column at the same slot (depth=0, slot=0).
        let parsed_gb =
            parse("SELECT o.id, (SELECT i.id FROM t i GROUP BY o.id) FROM t o").unwrap();
        let BoundStatement::Query(bq_gb) = bind(&parsed_gb, &cat, &[]).unwrap() else {
            panic!("expected Query");
        };
        let TypedExpr::ScalarSubquery { subquery, .. } = &bq_gb.select.projections[1].expr else {
            panic!("expected ScalarSubquery");
        };
        let err = crate::grouping::AggregatePlan::from_bound(subquery)
            .expect_err("ungrouped local i.id at slot 0 must not match outer o.id at depth 1");
        assert!(
            matches!(err, rizzdb_core::Error::InvalidQuery { .. }),
            "expected InvalidQuery for ungrouped local column, got {err:?}"
        );
    }
}
