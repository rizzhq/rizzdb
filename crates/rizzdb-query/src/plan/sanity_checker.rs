//! Post-optimization physical-plan sanity checker (`ADR-0062`).
//!
//! Verifies schema, column-liveness, ordering, and access-path invariants on both [`Plan`]
//! (produced by `plan()` / `plan_logical()`) and [`SqlPhysicalPlan`] (produced by
//! [`super::optimizer::PhysicalOptimizer`]). Runs automatically in debug/test builds and may be
//! called explicitly before execution.

use rizzdb_core::{ColumnId, DataType, Error, Result, TableDef};

use super::optimizer::SqlPhysicalPlan;
use super::{Plan, Scan};

fn fail(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        message: format!("physical plan sanity check failed: {}", msg.into()),
    }
}

fn check_live_col(def: &TableDef, col: ColumnId, ctx: &str) -> Result<DataType> {
    let idx = col.index();
    let Some(cdef) = def.columns.get(idx) else {
        return Err(fail(format!(
            "{ctx}: column id {idx} out of bounds for table {:?} ({} columns)",
            def.name,
            def.columns.len()
        )));
    };
    if def.evolution.dropped.contains_key(&col) {
        return Err(fail(format!(
            "{ctx}: column {:?} (id {idx}) is dropped in table {:?}",
            cdef.name, def.name
        )));
    }
    Ok(cdef.data_type)
}

/// Verifies structural, schema, column-liveness, ordering, and scan invariants on a physical
/// [`Plan`].
///
/// # Errors
///
/// Returns [`Error::InvalidQuery`] if any post-optimization invariant is violated.
pub fn verify_plan(plan: &Plan) -> Result<()> {
    let def = &plan.def;
    let q = &plan.query;

    // 1. Every `needed` column must exist and be live in `def`.
    for &c in &plan.needed {
        check_live_col(def, c, "needed")?;
    }

    // 2. Output schema length must match projection or `group_by + aggs`.
    if q.is_aggregate() {
        let expected = q.group_by.len() + q.aggs.len();
        if q.output.len() != expected {
            return Err(fail(format!(
                "aggregate output schema length {} != group_by({}) + aggs({})",
                q.output.len(),
                q.group_by.len(),
                q.aggs.len()
            )));
        }
        for (i, &c) in q.group_by.iter().enumerate() {
            let dt = check_live_col(def, c, "group_by")?;
            if q.output[i].1 != dt {
                return Err(fail(format!(
                    "group_by output slot {i} type {:?} != column type {dt:?}",
                    q.output[i].1
                )));
            }
        }
        for agg in &q.aggs {
            if let Some(c) = agg.column {
                check_live_col(def, c, "aggregate arg")?;
            }
        }
    } else {
        if q.output.len() != q.select.len() {
            return Err(fail(format!(
                "projection output schema length {} != select length {}",
                q.output.len(),
                q.select.len()
            )));
        }
        for (i, &c) in q.select.iter().enumerate() {
            let dt = check_live_col(def, c, "select")?;
            if q.output[i].1 != dt {
                return Err(fail(format!(
                    "select output slot {i} type {:?} != column type {dt:?}",
                    q.output[i].1
                )));
            }
        }
    }

    // 3. Every ORDER BY position must be within `q.output`.
    for &(pos, _) in &q.order_by {
        if pos >= q.output.len() {
            return Err(fail(format!(
                "ORDER BY output slot {pos} out of bounds (output len {})",
                q.output.len()
            )));
        }
    }

    // 4. Scan-specific invariants.
    match &plan.scan {
        Scan::RowPoint { key } => {
            if def.primary_key.len() != 1 {
                return Err(fail(format!(
                    "Scan::RowPoint requires single-column PK, table {:?} has {} PK columns",
                    def.name,
                    def.primary_key.len()
                )));
            }
            let pk_dt = check_live_col(def, def.primary_key[0], "RowPoint pk")?;
            if !pk_dt.admits(key) {
                return Err(fail(format!(
                    "Scan::RowPoint key {key:?} not admitted by PK type {pk_dt:?}"
                )));
            }
        }
        Scan::RowPoints { keys } => {
            if def.primary_key.len() != 1 {
                return Err(fail(format!(
                    "Scan::RowPoints requires single-column PK, table {:?} has {} PK columns",
                    def.name,
                    def.primary_key.len()
                )));
            }
            let pk_dt = check_live_col(def, def.primary_key[0], "RowPoints pk")?;
            for k in keys {
                if !pk_dt.admits(k) {
                    return Err(fail(format!(
                        "Scan::RowPoints key {k:?} not admitted by PK type {pk_dt:?}"
                    )));
                }
            }
        }
        Scan::RowRange { .. } => {
            if def.primary_key.is_empty() {
                return Err(fail(format!(
                    "Scan::RowRange requires a primary key on table {:?}",
                    def.name
                )));
            }
        }
        Scan::Bitmap { conds, .. } => {
            for cond in conds {
                if usize::from(cond.position) >= cond.index.bitmap_positions().len() {
                    return Err(fail(format!(
                        "Scan::Bitmap position {} out of bounds for index {:?}",
                        cond.position, cond.index.name
                    )));
                }
                check_live_col(def, cond.column(), "Bitmap cond")?;
            }
        }
        Scan::OrderedIndex { index, .. } => {
            if index.ordered_columns().is_empty() {
                return Err(fail(format!(
                    "Scan::OrderedIndex index {:?} has no ordered columns",
                    index.name
                )));
            }
        }
        Scan::OrderedIndexIn {
            index,
            lead_values,
            ranges,
            ..
        } => {
            if index.ordered_columns().is_empty() {
                return Err(fail(format!(
                    "Scan::OrderedIndexIn index {:?} has no ordered columns",
                    index.name
                )));
            }
            if lead_values.len() != ranges.len() {
                return Err(fail(format!(
                    "Scan::OrderedIndexIn lead_values({}) != ranges({})",
                    lead_values.len(),
                    ranges.len()
                )));
            }
        }
        Scan::TableColumns {
            pushdown,
            text_pushdown,
        } => {
            for vr in pushdown {
                check_live_col(def, vr.column, "TableColumns range pushdown")?;
            }
            for tf in text_pushdown {
                check_live_col(def, tf.column, "TableColumns text pushdown")?;
            }
        }
        Scan::IndexExtremes { sources } => {
            if !q.group_by.is_empty() {
                return Err(fail("Scan::IndexExtremes requires empty GROUP BY"));
            }
            if sources.len() != q.aggs.len() {
                return Err(fail(format!(
                    "Scan::IndexExtremes sources({}) != aggs({})",
                    sources.len(),
                    q.aggs.len()
                )));
            }
        }
        Scan::RowFull | Scan::Empty => {}
    }
    Ok(())
}

/// Verifies structural, schema, column-liveness, and access-path invariants on a lowered
/// [`SqlPhysicalPlan`].
///
/// # Errors
///
/// Returns [`Error::InvalidQuery`] if any invariant is violated.
pub(crate) fn verify_sql_physical_plan(plan: &SqlPhysicalPlan) -> Result<()> {
    match plan {
        SqlPhysicalPlan::PkPoint {
            def,
            key,
            projection,
            schema,
            ..
        } => {
            if def.primary_key.len() != 1 {
                return Err(fail("PkPoint requires single-column PK"));
            }
            let pk_dt = check_live_col(def, def.primary_key[0], "PkPoint pk")?;
            if *key != rizzdb_core::Value::Null && !pk_dt.admits(key) {
                return Err(fail(format!(
                    "PkPoint key {key:?} not admitted by PK type {pk_dt:?}"
                )));
            }
            verify_projection(def, projection, schema, "PkPoint")?;
        }
        SqlPhysicalPlan::PkInList {
            def,
            keys,
            projection,
            schema,
            ..
        } => {
            if def.primary_key.len() != 1 {
                return Err(fail("PkInList requires single-column PK"));
            }
            let pk_dt = check_live_col(def, def.primary_key[0], "PkInList pk")?;
            for k in keys {
                if !pk_dt.admits(k) {
                    return Err(fail(format!(
                        "PkInList key {k:?} not admitted by PK type {pk_dt:?}"
                    )));
                }
            }
            verify_projection(def, projection, schema, "PkInList")?;
        }
        SqlPhysicalPlan::PkRange {
            def,
            projection,
            schema,
            ..
        } => {
            if def.primary_key.len() != 1 {
                return Err(fail("PkRange requires single-column PK"));
            }
            check_live_col(def, def.primary_key[0], "PkRange pk")?;
            verify_projection(def, projection, schema, "PkRange")?;
        }
        SqlPhysicalPlan::FtsPushdown { plan, .. } => {
            if plan.needed_cols.len() != plan.needed_meta.len()
                || plan.needed_cols.len() != plan.needed_quals.len()
            {
                return Err(fail(
                    "FtsPushdown needed_cols/needed_meta/needed_quals length mismatch",
                ));
            }
            for &c in &plan.needed_cols {
                check_live_col(&plan.def, c, "FtsPushdown needed_cols")?;
            }
        }
        SqlPhysicalPlan::JsonBitmapScan { plan } | SqlPhysicalPlan::JsonBitmapAgg { plan } => {
            if plan.needed_cols.len() != plan.needed_meta.len()
                || plan.needed_cols.len() != plan.needed_quals.len()
            {
                return Err(fail(
                    "JsonBitmap needed_cols/needed_meta/needed_quals length mismatch",
                ));
            }
            for &c in &plan.needed_cols {
                check_live_col(&plan.def, c, "JsonBitmap needed_cols")?;
            }
            for jp in &plan.json_projs {
                check_live_col(&plan.def, jp.column, "JsonBitmap json_projs")?;
            }
        }
        SqlPhysicalPlan::Generic => {}
    }
    Ok(())
}

fn verify_projection(
    def: &TableDef,
    projection: &[(ColumnId, String, DataType)],
    schema: &[(String, DataType)],
    ctx: &str,
) -> Result<()> {
    if projection.len() != schema.len() {
        return Err(fail(format!(
            "{ctx}: projection length {} != schema length {}",
            projection.len(),
            schema.len()
        )));
    }
    for (i, ((cid, pname, pdt), (sname, sdt))) in projection.iter().zip(schema).enumerate() {
        let live_dt = check_live_col(def, *cid, ctx)?;
        if *pdt != live_dt || *sdt != live_dt || pname != sname {
            return Err(fail(format!(
                "{ctx}: slot {i} mismatch proj=({pname:?},{pdt:?}) schema=({sname:?},{sdt:?}) live={live_dt:?}"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AggFunc, BoundAgg, BoundQuery, Order, Query, plan};
    use rizzdb_core::{ColumnDef, TableDefInput, TableId, Value};
    use rizzdb_txn::{Engine, EngineConfig};
    use std::sync::Arc;

    fn sample_engine() -> (Engine, TableId) {
        let engine = Engine::create(
            Arc::new(rizzdb_log::SimVfs::new(0x6B97)),
            EngineConfig::default(),
        )
        .unwrap();
        let (tid, _) = engine
            .create_table(TableDefInput {
                name: "items".to_owned(),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "name".to_owned(),
                        data_type: DataType::Text,
                        nullable: true,
                    },
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();
        (engine, tid)
    }

    #[test]
    fn verify_plan_accepts_valid_plans_and_rejects_corrupted_invariants() {
        let (engine, _tid) = sample_engine();
        let ro = engine.begin_read_only();
        let q = Query::table("items")
            .select(["id", "name"])
            .order_by("id", Order::Asc);
        let valid = plan(&ro, &q).unwrap();
        verify_plan(&valid).unwrap();

        // 1. Out-of-bounds ColumnId in needed.
        let mut bad_col = valid.clone();
        bad_col.needed.push(ColumnId::new(99));
        assert!(verify_plan(&bad_col).is_err());

        // 2. Output schema length mismatch.
        let mut bad_schema = valid.clone();
        bad_schema.query.output.pop();
        assert!(verify_plan(&bad_schema).is_err());

        // 3. Out-of-bounds ORDER BY slot.
        let mut bad_order = valid.clone();
        bad_order.query.order_by = vec![(5, Order::Desc)];
        assert!(verify_plan(&bad_order).is_err());

        // 4. Non-admitted RowPoint key type.
        let mut bad_point = valid.clone();
        bad_point.scan = Scan::RowPoint {
            key: Value::text("not-an-int"),
        };
        assert!(verify_plan(&bad_point).is_err());

        // 5. IndexExtremes length mismatch.
        let mut bad_ext = valid;
        bad_ext.query = BoundQuery {
            select: Vec::new(),
            filter: None,
            group_by: Vec::new(),
            aggs: vec![BoundAgg {
                func: AggFunc::Max,
                column: Some(ColumnId::new(0)),
                input: DataType::Int64,
            }],
            order_by: Vec::new(),
            limit: None,
            output: vec![("max".to_owned(), DataType::Int64)],
        };
        bad_ext.scan = Scan::IndexExtremes {
            sources: Vec::new(),
        };
        assert!(verify_plan(&bad_ext).is_err());
    }
}
