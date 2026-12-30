//! `INSERT` execution (including `ON CONFLICT` and pre-write `RETURNING` snapshot semantics).

use rizzdb_core::result::ResultSet;
use rizzdb_core::{ColumnId, Error, Result, Row, RowId, Value};

use crate::expr::Env;

use super::{
    Arbiter, Assign, Capture, Conflict, Insert, InsertSource, Returning, WriteResult, Writer,
    check_row, default_value, dml_row_bytes,
};

impl Insert {
    pub(super) fn run(
        &self,
        env: Env<'_>,
        writer: &mut dyn Writer,
        cap: &mut Capture,
    ) -> Result<WriteResult> {
        let def = &*self.def;
        let returning_has_sub = self
            .returning
            .as_ref()
            .is_some_and(Returning::has_subqueries);
        let mut returned = Vec::new();
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
        let mut affected = 0;
        // The rows this statement inserted or updated: `DO UPDATE` may not touch one twice.
        let mut targets: rizzdb_core::FxSet<RowId> = rizzdb_core::FxSet::new();
        let track = self.conflict.as_ref().is_some_and(|c| c.update.is_some());
        let has_fks = !def.constraints.foreign_keys.is_empty();
        let parent_refs = self.conflict.as_ref().is_some_and(|c| c.referenced);
        // Rows to check against their parents once all are written (a row may reference one
        // the same statement writes), and the conflict updates of referenced rows.
        let mut fk_rows: Vec<RowId> = Vec::new();
        let mut parent_changes: Vec<(Row, Row)> = Vec::new();
        let mut aux_held = rizzdb_core::ctx::Reservation::new(env.rc);
        let mut record = |row: &Row| -> Result<()> {
            cap.key(|| {
                (!def.primary_key.is_empty()).then(|| {
                    def.primary_key
                        .iter()
                        .map(|&k| row.slot(def, k).clone())
                        .collect()
                })
            });
            if self.returning.is_some() && !returning_has_sub {
                let live: Vec<Value> = def
                    .live_columns()
                    .map(|(id, _)| row.slot(def, id).clone())
                    .collect();
                held.grow(
                    live.iter()
                        .map(rizzdb_core::query_memory::value_bytes)
                        .sum(),
                )?;
                returned.push(live);
            }
            Ok(())
        };
        // Resolve a single proposed row against any existing `ON CONFLICT` match without writing.
        enum Resolved {
            Insert(Row),
            Update {
                rid: RowId,
                existing: Row,
                updated: Row,
            },
            Skip,
        }
        let resolve = |values: Vec<Value>,
                       writer: &dyn Writer,
                       seen_targets: &rizzdb_core::FxSet<RowId>|
         -> Result<Resolved> {
            let row = self.finish_row(values, &env)?;
            let Some(c) = &self.conflict else {
                return Ok(Resolved::Insert(row));
            };
            let Some(rid) = self.probe(c, &row, writer)? else {
                return Ok(Resolved::Insert(row));
            };
            let Some(u) = &c.update else {
                return Ok(Resolved::Skip);
            };
            if seen_targets.contains(&rid) {
                return Err(Error::CardinalityViolation {
                    message: "ON CONFLICT DO UPDATE command cannot affect row a second time"
                        .to_owned(),
                });
            }
            let existing = writer
                .row(self.table, rid)?
                .ok_or_else(|| Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "conflicting row disappeared during ON CONFLICT DO UPDATE".to_owned(),
                })?;
            let old: Vec<Value> = (0..def.columns.len())
                .map(|i| {
                    existing
                        .slot(def, ColumnId::new(u16::try_from(i).expect("fits")))
                        .clone()
                })
                .collect();
            if let Some(f) = &u.filter
                && !crate::expr::expect_bool_condition(
                    f.eval_with(&old, row.values(), &env, writer)?,
                    "ON CONFLICT WHERE",
                )?
            {
                return Ok(Resolved::Skip);
            }
            let mut upd_vals = old.clone();
            for (id, assign) in u.changed.iter().zip(&u.assigns) {
                let v = match assign {
                    Assign::Default(d) => default_value(def, *id, d.as_ref(), &env)?,
                    Assign::Literal(v) => v.clone(),
                    Assign::Expr(e) => e.eval_with(&old, row.values(), &env, writer)?,
                    Assign::JoinedExpr { .. } => unreachable!("ON CONFLICT never binds JoinedExpr"),
                };
                upd_vals[id.index()] = v.coerce_for_assignment_with_enums(
                    def.columns[id.index()].data_type,
                    env.rc.time_zone(),
                    &|id| env.rc.enum_def(id),
                )?;
            }
            let updated = self.finish_row(upd_vals, &env)?;
            Ok(Resolved::Update {
                rid,
                existing,
                updated,
            })
        };
        let mut apply_resolved = |res: Resolved,
                                  writer: &mut dyn Writer,
                                  reprobe_insert: bool,
                                  targets: &mut rizzdb_core::FxSet<RowId>|
         -> Result<bool> {
            match res {
                Resolved::Skip => Ok(false),
                Resolved::Update {
                    rid,
                    existing,
                    updated,
                } => {
                    if targets.contains(&rid) {
                        return Err(Error::CardinalityViolation {
                            message:
                                "ON CONFLICT DO UPDATE command cannot affect row a second time"
                                    .to_owned(),
                        });
                    }
                    record(&updated)?;
                    if has_fks {
                        aux_held.grow(std::mem::size_of::<RowId>())?;
                        fk_rows.push(rid);
                    }
                    if parent_refs {
                        aux_held.grow(
                            dml_row_bytes(&existing).saturating_add(dml_row_bytes(&updated)),
                        )?;
                        parent_changes.push((existing, updated.clone()));
                    }
                    writer.update_row(self.table, rid, updated)?;
                    if targets.insert(rid) {
                        aux_held.grow(std::mem::size_of::<RowId>().saturating_mul(2))?;
                    }
                    affected += 1;
                    Ok(true)
                }
                Resolved::Insert(row) => {
                    if reprobe_insert
                        && let Some(c) = &self.conflict
                        && self.probe(c, &row, &*writer)?.is_some()
                    {
                        if c.update.is_some() {
                            return Err(Error::CardinalityViolation {
                                message:
                                    "ON CONFLICT DO UPDATE command cannot affect row a second time"
                                        .to_owned(),
                            });
                        }
                        return Ok(false);
                    }
                    record(&row)?;
                    let rid = writer.insert_row(self.table, row)?;
                    if track && targets.insert(rid) {
                        aux_held.grow(std::mem::size_of::<RowId>().saturating_mul(2))?;
                    }
                    if has_fks {
                        aux_held.grow(std::mem::size_of::<RowId>())?;
                        fk_rows.push(rid);
                    }
                    affected += 1;
                    Ok(true)
                }
            }
        };

        let mut prep_held = rizzdb_core::ctx::Reservation::new(env.rc);
        let mut pre_targets: rizzdb_core::FxSet<RowId> = rizzdb_core::FxSet::new();
        let mut pre_writes: Vec<Resolved> = Vec::new();
        let mut live_rows: Vec<Vec<Value>> = Vec::new();
        let mut write_to_ret: Vec<Option<usize>> = Vec::new();
        let mut enqueue = |values: Vec<Value>, writer: &mut dyn Writer| -> Result<()> {
            let seen = if returning_has_sub {
                &pre_targets
            } else {
                &targets
            };
            let res = resolve(values, &*writer, seen)?;
            if !returning_has_sub {
                apply_resolved(res, writer, false, &mut targets)?;
                return Ok(());
            }
            if let Resolved::Update { rid, .. } = &res
                && pre_targets.insert(*rid)
            {
                prep_held.grow(std::mem::size_of::<RowId>().saturating_mul(2))?;
            }
            let live_opt = match &res {
                Resolved::Insert(r) => Some(r),
                Resolved::Update { updated, .. } => Some(updated),
                Resolved::Skip => None,
            }
            .map(|r| {
                def.live_columns()
                    .map(|(id, _)| r.slot(def, id).clone())
                    .collect::<Vec<_>>()
            });
            if let Some(live) = live_opt {
                prep_held.grow(
                    live.iter()
                        .map(rizzdb_core::query_memory::value_bytes)
                        .sum(),
                )?;
                write_to_ret.push(Some(live_rows.len()));
                live_rows.push(live);
            } else {
                write_to_ret.push(None);
            }
            match &res {
                Resolved::Insert(r) => prep_held.grow(dml_row_bytes(r))?,
                Resolved::Update {
                    existing, updated, ..
                } => prep_held
                    .grow(dml_row_bytes(existing).saturating_add(dml_row_bytes(updated)))?,
                Resolved::Skip => {}
            }
            pre_writes.push(res);
            Ok(())
        };

        match &self.source {
            InsertSource::Values(rows) => {
                let values_have_sub = rows.iter().flatten().any(|a| match a {
                    Assign::Expr(e) => e.has_subqueries(),
                    _ => false,
                });
                if values_have_sub && !returning_has_sub {
                    let mut vals_held = rizzdb_core::ctx::Reservation::new(env.rc);
                    let mut prepared_rows = Vec::with_capacity(rows.len());
                    for row in rows {
                        env.rc.check_cancel()?;
                        let mut values = self.defaults_row(&self.slots[..row.len()], &env)?;
                        for (id, assign) in self.slots.iter().zip(row) {
                            let dt = def.columns[id.index()].data_type;
                            values[id.index()] = match assign {
                                Assign::Default(_) => {
                                    default_value(def, *id, self.defaults.get(id), &env)?
                                }
                                Assign::Literal(v) => v.clone().coerce_for_assignment_with_enums(
                                    dt,
                                    env.rc.time_zone(),
                                    &|id| env.rc.enum_def(id),
                                )?,
                                Assign::Expr(e) => e
                                    .eval_with(&[], &[], &env, &*writer)?
                                    .coerce_for_assignment_with_enums(
                                        dt,
                                        env.rc.time_zone(),
                                        &|id| env.rc.enum_def(id),
                                    )?,
                                Assign::JoinedExpr { .. } => {
                                    unreachable!("INSERT VALUES never binds JoinedExpr")
                                }
                            };
                        }
                        vals_held.grow(
                            values
                                .iter()
                                .map(rizzdb_core::query_memory::value_bytes)
                                .sum(),
                        )?;
                        prepared_rows.push(values);
                    }
                    for values in prepared_rows {
                        enqueue(values, writer)?;
                    }
                    drop(vals_held);
                } else {
                    for row in rows {
                        env.rc.check_cancel()?;
                        let mut values = self.defaults_row(&self.slots[..row.len()], &env)?;
                        for (id, assign) in self.slots.iter().zip(row) {
                            let dt = def.columns[id.index()].data_type;
                            values[id.index()] = match assign {
                                Assign::Default(_) => {
                                    default_value(def, *id, self.defaults.get(id), &env)?
                                }
                                Assign::Literal(v) => v.clone().coerce_for_assignment_with_enums(
                                    dt,
                                    env.rc.time_zone(),
                                    &|id| env.rc.enum_def(id),
                                )?,
                                Assign::Expr(e) if values_have_sub => e
                                    .eval_with(&[], &[], &env, &*writer)?
                                    .coerce_for_assignment_with_enums(
                                        dt,
                                        env.rc.time_zone(),
                                        &|id| env.rc.enum_def(id),
                                    )?,
                                Assign::Expr(e) => {
                                    e.eval_pure(&[], &env)?.coerce_for_assignment_with_enums(
                                        dt,
                                        env.rc.time_zone(),
                                        &|id| env.rc.enum_def(id),
                                    )?
                                }
                                Assign::JoinedExpr { .. } => {
                                    unreachable!("INSERT VALUES never binds JoinedExpr")
                                }
                            };
                        }
                        enqueue(values, writer)?;
                    }
                }
            }
            InsertSource::Select(plan) => {
                // Stream the source through a bounded-memory `RowSpillBuffer` before the first
                // write: preserves self-insert snapshot semantics while keeping memory bounded
                // (`ADR-0081`).
                let mut row_buf = writer.row_spill_buffer();
                {
                    let storage: &dyn crate::storage::Storage = &*writer;
                    for b in plan.run(env.clone(), storage)? {
                        let b = b?;
                        for i in 0..b.len() {
                            env.rc.check_cancel()?;
                            let vals: Vec<Value> = b.columns().iter().map(|c| c.get(i)).collect();
                            row_buf.push(vals)?;
                        }
                    }
                }
                let arity = row_buf.first_arity().unwrap_or(self.slots.len());
                if arity > self.slots.len() {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: format!(
                            "INSERT ... SELECT expected at most {} columns, got {}",
                            self.slots.len(),
                            arity
                        ),
                    });
                }
                let provided_slots: Vec<ColumnId> = self.slots[..arity]
                    .iter()
                    .copied()
                    .filter(|id| !self.overridden_slots.contains(id))
                    .collect();
                row_buf.for_each_row(|row| {
                    env.rc.check_cancel()?;
                    let mut values = self.defaults_row(&provided_slots, &env)?;
                    for (id, v) in self.slots[..arity].iter().zip(row) {
                        if !self.overridden_slots.contains(id) {
                            values[id.index()] = v.coerce_for_assignment_with_enums(
                                def.columns[id.index()].data_type,
                                env.rc.time_zone(),
                                &|id| env.rc.enum_def(id),
                            )?;
                        }
                    }
                    enqueue(values, writer)
                })?;
            }
        }
        let pre_returning = if returning_has_sub {
            let ret_plan = self
                .returning
                .as_ref()
                .expect("returning_has_sub implies returning is Some");
            let pre_projected = ret_plan.project(&live_rows, &env, &*writer)?;
            let mut pre_rows: Vec<Option<Vec<Value>>> =
                pre_projected.rows().map(|r| Some(r.to_vec())).collect();
            let mut kept_rows = Vec::with_capacity(pre_rows.len());
            for (res, ret_idx) in pre_writes.into_iter().zip(write_to_ret) {
                if apply_resolved(res, writer, true, &mut targets)?
                    && let Some(i) = ret_idx
                    && let Some(r) = pre_rows[i].take()
                {
                    kept_rows.push(r);
                }
            }
            Some(ResultSet::from_rows(ret_plan.columns.clone(), kept_rows))
        } else {
            None
        };
        drop(prep_held);
        writer.parent_updated(def, &parent_changes, env.rc)?;
        for rid in fk_rows {
            env.rc.check_cancel()?;
            if let Some(row) = writer.row(self.table, rid)? {
                writer.check_foreign_keys(def, &row)?;
            }
        }
        let returning = if returning_has_sub {
            pre_returning
        } else {
            self.returning
                .as_ref()
                .map(|r| r.project(&returned, &env, &*writer))
                .transpose()?
        };
        Ok(WriteResult {
            affected,
            returning,
            written_keys: None,
        })
    }

    /// The existing row `row` conflicts with under `c`'s arbiter.
    fn probe(&self, c: &Conflict, row: &Row, writer: &dyn Writer) -> Result<Option<RowId>> {
        let def = &*self.def;
        let pk = || -> Result<Option<RowId>> {
            if def.primary_key.is_empty() {
                return Ok(None);
            }
            let mut key = Vec::with_capacity(def.primary_key.len());
            for id in &def.primary_key {
                match row.slot(def, *id) {
                    Value::Null => return Ok(None),
                    v => key.push(v.clone()),
                }
            }
            writer.row_id_by_pk(self.table, &key)
        };
        match &c.arbiter {
            Arbiter::PrimaryKey => pk(),
            Arbiter::UniqueIndex(ix) => writer.row_id_by_unique_index(self.table, *ix, row),
            Arbiter::Any(ixs) => {
                if let Some(rid) = pk()? {
                    return Ok(Some(rid));
                }
                for ix in ixs {
                    if let Some(rid) = writer.row_id_by_unique_index(self.table, *ix, row)? {
                        return Ok(Some(rid));
                    }
                }
                Ok(None)
            }
        }
    }

    /// A new row: the default of every live column outside `specified`, `NULL` elsewhere.
    fn defaults_row(&self, specified: &[ColumnId], env: &Env<'_>) -> Result<Vec<Value>> {
        let def = &*self.def;
        (0..def.columns.len())
            .map(|i| {
                let id = ColumnId::new(u16::try_from(i).expect("columns fit in u16"));
                if def.is_dropped(id) || specified.contains(&id) {
                    Ok(Value::Null)
                } else {
                    default_value(def, id, self.defaults.get(&id), env)
                }
            })
            .collect()
    }

    /// `values` bounded to the column types and checked: the row to write.
    fn finish_row(&self, mut values: Vec<Value>, env: &Env<'_>) -> Result<Row> {
        let def = &*self.def;
        def.apply_type_bounds(&mut values)?;
        let row = Row::new(values);
        def.check_row(&row)?;
        check_row(def, &self.checks, row.values(), env)?;
        Ok(row)
    }
}
