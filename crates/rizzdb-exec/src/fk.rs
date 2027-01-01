//! Referential integrity of writes (docs/internals/mvcc-and-transactions.md): a written child row's foreign keys must find
//! their parent keys (`MATCH SIMPLE`: a `NULL` column passes), and a deleted or re-keyed parent
//! row applies each referencing key's action (`RESTRICT`, `NO ACTION`, `CASCADE`,
//! `SET NULL`), recursively.

use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::{
    ColumnId, Error, ForeignKeyAction, ForeignKeyConstraint, Result, Row, RowId, TableDef, TableId,
    Value,
};
use rizzdb_txn::Txn;

use crate::expr::Env;

/// The deepest chain of cascades a statement may start: a cyclic graph fails rather than
/// recurse without bound.
const MAX_CASCADE_DEPTH: usize = 64;

/// The constraint name a violation reports: its own, else PostgreSQL's
/// `{table}_{col1}_{col2}_fkey`.
pub fn display_name(def: &TableDef, fk: &ForeignKeyConstraint) -> String {
    if let Some(name) = &fk.name {
        return name.clone();
    }
    let cols: Vec<&str> = fk
        .columns
        .iter()
        .map(|cid| def.columns[cid.index()].name.as_str())
        .collect();
    format!("{}_{}_fkey", def.name, cols.join("_"))
}

fn sorted(cols: &[ColumnId]) -> Vec<ColumnId> {
    let mut out = cols.to_vec();
    out.sort();
    out
}

/// Every live table's foreign key that references `parent`.
fn referencing(txn: &Txn<'_>, parent: TableId) -> Vec<(TableDef, ForeignKeyConstraint)> {
    let mut out = Vec::new();
    for t in txn.live_tables() {
        for fk in &t.constraints.foreign_keys {
            if fk.parent_table == parent {
                out.push((t.clone(), fk.clone()));
            }
        }
    }
    out
}

/// Whether the parent table holds the key `vals` in `columns`, registering the read for
/// commit-time coordination (ADR-0017) through its primary key or a unique index.
fn parent_key_exists(
    txn: &mut Txn<'_>,
    parent: TableId,
    columns: &[ColumnId],
    vals: &[Value],
) -> Result<bool> {
    let def = txn.table_def(parent)?;
    let mut coerced = Vec::with_capacity(vals.len());
    for (&c, v) in columns.iter().zip(vals) {
        let pty = def.columns[c.index()].data_type;
        match v.clone().coerce_numeric_literal(pty) {
            Ok(cv) if pty.admits(&cv) => coerced.push(cv),
            _ => return Ok(false),
        }
    }
    if def.has_primary_key() && columns.len() == def.primary_key.len() {
        let key: Option<Vec<Value>> = def
            .primary_key
            .iter()
            .map(|k| {
                columns
                    .iter()
                    .position(|c| c == k)
                    .map(|p| coerced[p].clone())
            })
            .collect();
        if let Some(key) = key {
            return txn.assert_pk_exists(parent, &key);
        }
    }
    let target = sorted(columns);
    if let Some(ix) = txn
        .active_unique_indexes_of(parent)
        .into_iter()
        .find(|ix| sorted(&ix.columns()) == target)
    {
        let mut probe = vec![Value::Null; def.columns.len()];
        for (c, v) in columns.iter().zip(&coerced) {
            probe[c.index()] = v.clone();
        }
        return txn.assert_unique_index_exists(parent, ix.id, &Row::new(probe));
    }
    // Every valid foreign key is backed by the parent's primary key or a unique index: an
    // untracked scan would skip the commit-time coordination.
    Err(Error::SchemaChanged { table: parent })
}

/// Checks the outgoing foreign keys of `row` of `def`.
pub fn check_row(txn: &mut Txn<'_>, def: &TableDef, row: &Row) -> Result<()> {
    for fk in &def.constraints.foreign_keys {
        let Some(vals) = tuple(def, row, &fk.columns) else {
            continue;
        };
        if !parent_key_exists(txn, fk.parent_table, &fk.parent_columns, &vals)? {
            return Err(Error::foreign_key_violation(
                def.name.clone(),
                display_name(def, fk),
            ));
        }
    }
    Ok(())
}

/// The values of `cols` in `row`, or `None` when one is `NULL`.
fn tuple(def: &TableDef, row: &Row, cols: &[ColumnId]) -> Option<Vec<Value>> {
    cols.iter()
        .map(|&c| match row.slot(def, c) {
            Value::Null => None,
            v => Some(v.clone()),
        })
        .collect()
}

/// The child rows whose `fk` columns hold one of `keys`, with the index of that key.
fn matching_children(
    txn: &Txn<'_>,
    child: &TableDef,
    fk: &ForeignKeyConstraint,
    keys: &[Vec<Value>],
    first_only: bool,
    held: &mut Reservation<'_>,
    rc: &dyn Resources,
) -> Result<Vec<(RowId, Row, usize)>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let mut lookup_held = Reservation::new(rc);
    let mut lookup: rizzdb_core::TrackedHashMap<Vec<rizzdb_core::SqlSetKey>, usize> =
        rizzdb_core::TrackedHashMap::new_query(rc.tracked_resources());
    for (i, k) in keys.iter().enumerate() {
        rc.check_cancel()?;
        let entry_bytes = k
            .iter()
            .map(rizzdb_core::query_memory::value_bytes)
            .sum::<usize>();
        lookup_held.grow(entry_bytes)?;
        lookup.try_insert(k.iter().cloned().map(rizzdb_core::SqlSetKey).collect(), i)?;
    }
    let mut out = Vec::new();
    txn.scan_chunks(child.id, |chunk| {
        for (rid, row) in chunk {
            rc.check_cancel()?;
            let Some(vals) = tuple(child, &row, &fk.columns) else {
                continue;
            };
            let probe: Vec<rizzdb_core::SqlSetKey> =
                vals.into_iter().map(rizzdb_core::SqlSetKey).collect();
            if let Some(&i) = lookup.get(&probe) {
                held.grow(
                    row.values()
                        .iter()
                        .map(rizzdb_core::query_memory::value_bytes)
                        .sum::<usize>()
                        .saturating_add(std::mem::size_of::<(RowId, Row, usize)>()),
                )?;
                out.push((rid, row, i));
                if first_only {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    })?;
    Ok(out)
}

/// Every column of `row` of `def`, dropped ones included.
fn all_values(def: &TableDef, row: &Row) -> Vec<Value> {
    (0..def.columns.len())
        .map(|i| {
            row.slot(def, ColumnId::new(u16::try_from(i).expect("fits")))
                .clone()
        })
        .collect()
}

/// Minimal catalog lookup for binding child column `DEFAULT` expressions inside FK actions
/// (resolving user-defined enum casts in the child table's schema, `public`, or any live schema).
struct TxnEnumCatalog<'a, 'e> {
    txn: &'a Txn<'e>,
    child_schema: &'a str,
}

impl rizzdb_sql::CatalogLookup for TxnEnumCatalog<'_, '_> {
    fn table_id(&self, name: &str) -> Result<TableId> {
        Err(Error::UnknownTableName {
            name: name.to_owned(),
        })
    }

    fn table_def(&self, table: TableId) -> Result<std::sync::Arc<TableDef>> {
        self.txn.table_def(table)
    }

    fn resolve_enum(&self, name: &str) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
        let sp = [self.child_schema.to_owned(), "public".to_owned()];
        if let Some(def) = self.txn.resolve_enum(name, &sp) {
            return Some(def);
        }
        if !name.contains('.') {
            let target = name.to_ascii_lowercase();
            return self.txn.live_enums().into_iter().find(|e| {
                rizzdb_core::split_schema_name(&e.name)
                    .1
                    .eq_ignore_ascii_case(&target)
            });
        }
        None
    }

    fn enum_def(
        &self,
        id: rizzdb_core::EnumTypeId,
    ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
        self.txn.enum_def(id)
    }
}

const DEFAULT_CLAUSE: rizzdb_sql::row_bind::RowClause<'static> = rizzdb_sql::row_bind::RowClause {
    place: "in DEFAULT expression",
    params: false,
    subqueries: false,
};

/// Evaluates the default value of `cid` on `child` for one row undergoing `ON DELETE/UPDATE SET
/// DEFAULT` (`docs/internals/mvcc-and-transactions.md`).
fn eval_fk_default_value(
    txn: &Txn<'_>,
    child: &TableDef,
    cid: ColumnId,
    catalog_funcs: Option<&crate::expr::CatalogFuncs>,
    rc: &dyn Resources,
) -> Result<Value> {
    if child.is_dropped(cid) {
        return Ok(Value::Null);
    }
    if let Some(raw_sql) = child.constraints.default_exprs.get(&cid) {
        let dt = child.columns[cid.index()].data_type;
        let (child_schema, _) = rizzdb_core::split_schema_name(&child.name);
        let cat = TxnEnumCatalog { txn, child_schema };
        let bound = rizzdb_sql::row_bind::RowBinder::new(rizzdb_sql::row_bind::RowScope::Constant)?
            .bind_sql_with_catalog(&cat, raw_sql, DEFAULT_CLAUSE)?;
        let raw_val = if let Ok(Some(v)) = dt.parse_decimal_literal(raw_sql.trim()) {
            v
        } else if let rizzdb_sql::TypedExpr::Literal(Value::Text(s), _) = &bound.expr
            && dt != rizzdb_core::DataType::Text
        {
            match dt {
                rizzdb_core::DataType::Enum(_)
                | rizzdb_core::DataType::Array(rizzdb_core::ArrayElemType::Enum(_)) => {
                    dt.parse_pg_text_param_with_enums(s, rc.time_zone(), &|id| txn.enum_def(id))?
                }
                _ => dt.parse_assignment_value_in_tz(s, rc.time_zone())?,
            }
        } else {
            let env = Env {
                params: crate::expr::EnvRef::Borrowed(&[]),
                rc,
                catalog_funcs,
                scans: &[],
                cte_tables: None,
                init_plans: None,
            };
            let raw = crate::expr::eval_row(&bound.expr, &[], &[], &env)?;
            raw.coerce_for_assignment_with_enums(dt, rc.time_zone(), &|id| txn.enum_def(id))?
        };
        return Ok(raw_val);
    }
    Ok(child.insert_default_fallback(cid).clone())
}

/// `values` bounded to the child's column types and checked against its `CHECK`s.
fn checked_child(
    txn: &Txn<'_>,
    def: &TableDef,
    mut values: Vec<Value>,
    catalog_funcs: Option<&crate::expr::CatalogFuncs>,
    rc: &dyn Resources,
) -> Result<Row> {
    def.apply_type_bounds(&mut values)?;
    let env = Env {
        params: crate::expr::EnvRef::Borrowed(&[]),
        rc,
        catalog_funcs,
        scans: &[],
        cte_tables: None,
        init_plans: None,
    };
    let (child_schema, _) = rizzdb_core::split_schema_name(&def.name);
    let cat = TxnEnumCatalog { txn, child_schema };
    for (name, check) in rizzdb_sql::row_bind::bind_checks_with_catalog(&cat, def)? {
        let input: Vec<Value> = check
            .inputs
            .iter()
            .map(|&(_, id)| values[id.index()].clone())
            .collect();
        match crate::expr::eval_row(&check.expr, &input, &[], &env)? {
            Value::Bool(true) | Value::Null => {}
            Value::Bool(false) => {
                return Err(Error::check_violation(
                    def.name.clone(),
                    name.unwrap_or_else(|| format!("{}_check", def.name)),
                ));
            }
            other => {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::DatatypeMismatch,
                    message: format!("CHECK constraint must evaluate to boolean, found {other:?}"),
                });
            }
        }
    }
    Ok(Row::new(values))
}

fn too_deep(depth: usize) -> Result<()> {
    if depth > MAX_CASCADE_DEPTH {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("foreign key cascade depth exceeded limit ({MAX_CASCADE_DEPTH})"),
        });
    }
    Ok(())
}

fn violation(fk: &ForeignKeyConstraint, child: &TableDef, action: ForeignKeyAction) -> Error {
    let table = child.name.clone();
    let constraint = display_name(child, fk);
    if action == ForeignKeyAction::Restrict {
        Error::restrict_violation(table, constraint)
    } else {
        Error::foreign_key_violation(table, constraint)
    }
}

/// Applies the `ON DELETE` actions of the keys referencing `parent`, whose rows `deleted` the
/// statement deleted.
pub(crate) fn parent_deleted(
    txn: &mut Txn<'_>,
    parent: &TableDef,
    deleted: &[Row],
    depth: usize,
    catalog_funcs: Option<&crate::expr::CatalogFuncs>,
    rc: &dyn Resources,
) -> Result<()> {
    if deleted.is_empty() {
        return Ok(());
    }
    too_deep(depth)?;
    let mut held = Reservation::new(rc);
    let mut recheck: Vec<(TableDef, Vec<RowId>)> = Vec::new();
    for (child, fk) in referencing(txn, parent.id) {
        let mut keys_held = Reservation::new(rc);
        let mut seen = rizzdb_core::TrackedHashSet::new_query(rc.tracked_resources());
        let mut keys = Vec::new();
        for row in deleted {
            rc.check_cancel()?;
            if let Some(k) = tuple(parent, row, &fk.parent_columns)
                && seen.try_insert(k.clone())?
            {
                let kb = k
                    .iter()
                    .map(rizzdb_core::query_memory::value_bytes)
                    .sum::<usize>()
                    .saturating_mul(2);
                keys_held.grow(kb)?;
                keys.push(k);
            }
        }
        drop(seen);
        let first_only = matches!(
            fk.on_delete,
            ForeignKeyAction::Restrict | ForeignKeyAction::NoAction
        );
        let matching = matching_children(txn, &child, &fk, &keys, first_only, &mut held, rc)?;
        drop(keys);
        drop(keys_held);
        if matching.is_empty() {
            continue;
        }
        match fk.on_delete {
            ForeignKeyAction::Restrict | ForeignKeyAction::NoAction => {
                return Err(violation(&fk, &child, fk.on_delete));
            }
            ForeignKeyAction::Cascade => {
                held.grow(matching.len().saturating_mul(std::mem::size_of::<RowId>()))?;
                let ids: Vec<RowId> = matching.iter().map(|(rid, _, _)| *rid).collect();
                let rows: Vec<Row> = matching.into_iter().map(|(_, row, _)| row).collect();
                if ids.len() == 1 {
                    txn.delete(child.id, ids[0])?;
                } else {
                    txn.delete_batch(child.id, &ids)?;
                }
                parent_deleted(txn, &child, &rows, depth + 1, catalog_funcs, rc)?;
            }
            ForeignKeyAction::SetNull | ForeignKeyAction::SetDefault => {
                held.grow(matching.len().saturating_mul(std::mem::size_of::<RowId>()))?;
                let mut changed = Vec::with_capacity(matching.len());
                let mut ids = Vec::with_capacity(matching.len());
                for (rid, old, _) in matching {
                    rc.check_cancel()?;
                    let mut values = all_values(&child, &old);
                    for c in &fk.columns {
                        values[c.index()] = if fk.on_delete == ForeignKeyAction::SetDefault {
                            eval_fk_default_value(txn, &child, *c, catalog_funcs, rc)?
                        } else {
                            Value::Null
                        };
                    }
                    let new = checked_child(txn, &child, values, catalog_funcs, rc)?;
                    let new_bytes = new
                        .values()
                        .iter()
                        .map(rizzdb_core::query_memory::value_bytes)
                        .sum::<usize>()
                        .saturating_add(std::mem::size_of::<(Row, Row)>());
                    held.grow(new_bytes)?;
                    txn.update(child.id, rid, new.clone())?;
                    ids.push(rid);
                    changed.push((old, new));
                }
                parent_updated(txn, &child, &changed, depth + 1, catalog_funcs, rc)?;
                recheck.push((child, ids));
            }
        }
    }
    recheck_children(txn, recheck, rc)
}

/// Applies the `ON UPDATE` actions of the keys referencing `parent`, whose rows the statement
/// changed from `.0` to `.1`.
pub(crate) fn parent_updated(
    txn: &mut Txn<'_>,
    parent: &TableDef,
    changed: &[(Row, Row)],
    depth: usize,
    catalog_funcs: Option<&crate::expr::CatalogFuncs>,
    rc: &dyn Resources,
) -> Result<()> {
    if changed.is_empty() {
        return Ok(());
    }
    too_deep(depth)?;
    let mut held = Reservation::new(rc);
    let mut recheck: Vec<(TableDef, Vec<RowId>)> = Vec::new();
    for (child, fk) in referencing(txn, parent.id) {
        let mut keys_held = Reservation::new(rc);
        let mut changes: Vec<(Vec<Value>, Vec<Value>)> = Vec::new();
        for (old, new) in changed {
            rc.check_cancel()?;
            let Some(old_key) = tuple(parent, old, &fk.parent_columns) else {
                continue;
            };
            let new_key: Vec<Value> = fk
                .parent_columns
                .iter()
                .map(|&c| new.slot(parent, c).clone())
                .collect();
            if old_key == new_key {
                continue;
            }
            // `NO ACTION` is checked against the parent keys at the statement's end: a key
            // another row took over is still there. The other actions apply to every changed key.
            if fk.on_update == ForeignKeyAction::NoAction
                && parent_key_exists(txn, parent.id, &fk.parent_columns, &old_key)?
            {
                continue;
            }
            let cb = old_key
                .iter()
                .map(rizzdb_core::query_memory::value_bytes)
                .sum::<usize>()
                .saturating_mul(2)
                .saturating_add(
                    new_key
                        .iter()
                        .map(rizzdb_core::query_memory::value_bytes)
                        .sum::<usize>(),
                )
                .saturating_add(64);
            keys_held.grow(cb)?;
            changes.push((old_key, new_key));
        }
        let old_keys: Vec<Vec<Value>> = changes.iter().map(|(o, _)| o.clone()).collect();
        let first_only = matches!(
            fk.on_update,
            ForeignKeyAction::Restrict | ForeignKeyAction::NoAction
        );
        let matching = matching_children(txn, &child, &fk, &old_keys, first_only, &mut held, rc)?;
        drop(old_keys);
        if matching.is_empty() {
            continue;
        }
        if matches!(
            fk.on_update,
            ForeignKeyAction::Restrict | ForeignKeyAction::NoAction
        ) {
            return Err(violation(&fk, &child, fk.on_update));
        }
        held.grow(matching.len().saturating_mul(std::mem::size_of::<RowId>()))?;
        let mut child_changes = Vec::with_capacity(matching.len());
        let mut ids = Vec::with_capacity(matching.len());
        for (rid, old, i) in matching {
            rc.check_cancel()?;
            let mut values = all_values(&child, &old);
            match fk.on_update {
                ForeignKeyAction::Cascade => {
                    for (c, v) in fk.columns.iter().zip(&changes[i].1) {
                        let dt = child.columns[c.index()].data_type;
                        values[c.index()] = v.clone().coerce_numeric_literal(dt)?;
                    }
                }
                ForeignKeyAction::SetNull => {
                    for c in &fk.columns {
                        values[c.index()] = Value::Null;
                    }
                }
                ForeignKeyAction::SetDefault => {
                    for c in &fk.columns {
                        values[c.index()] =
                            eval_fk_default_value(txn, &child, *c, catalog_funcs, rc)?;
                    }
                }
                ForeignKeyAction::Restrict | ForeignKeyAction::NoAction => unreachable!(),
            }
            let new = checked_child(txn, &child, values, catalog_funcs, rc)?;
            let new_bytes = new
                .values()
                .iter()
                .map(rizzdb_core::query_memory::value_bytes)
                .sum::<usize>()
                .saturating_add(std::mem::size_of::<(Row, Row)>());
            held.grow(new_bytes)?;
            txn.update(child.id, rid, new.clone())?;
            ids.push(rid);
            child_changes.push((old, new));
        }
        drop(changes);
        drop(keys_held);
        parent_updated(txn, &child, &child_changes, depth + 1, catalog_funcs, rc)?;
        recheck.push((child, ids));
    }
    recheck_children(txn, recheck, rc)
}

/// Checks the outgoing keys of the child rows an action rewrote, once all actions ran.
fn recheck_children(
    txn: &mut Txn<'_>,
    recheck: Vec<(TableDef, Vec<RowId>)>,
    rc: &dyn Resources,
) -> Result<()> {
    for (child, ids) in recheck {
        for rid in ids {
            rc.check_cancel()?;
            if let Some(row) = txn.get(child.id, rid)? {
                check_row(txn, &child, &row)?;
            }
        }
    }
    Ok(())
}
