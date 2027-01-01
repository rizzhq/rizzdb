//! `ANALYZE [VERBOSE] [table [(col, ...)] [, ...]]` execution collecting native `JSONB`
//! path-level planner statistics (`docs/internals/query-execution.md`).

use std::sync::Arc;

use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::{
    ColumnId, DataType, Error, JsonbPathStatsBuilder, ParsedObjectName, Result, TableId, Value,
};
use rizzdb_exec::storage::{ScanFilters, Storage};
use rizzdb_txn::{Engine, Txn};

use super::ddl::resolve_table;
use crate::{SqlResult, Statement};

/// Executes `ANALYZE` outside an explicit transaction block under a read-only snapshot.
pub(super) fn exec_analyze(
    engine: &Engine,
    targets: &[(ParsedObjectName, Vec<String>)],
    statement: &Arc<Statement>,
) -> Result<SqlResult> {
    let ro = engine.begin_read_only();
    let entered = statement.enter_in_txn(&ro);
    let res = exec_analyze_in_txn(&ro, targets);
    drop(entered);
    drop(ro);
    res
}

/// Executes `ANALYZE` using `txn`'s visible snapshot (so uncommitted rows inserted earlier in the
/// same transaction are reflected in the collected `JSONB` path statistics, matching PostgreSQL).
pub(super) fn exec_analyze_in_txn(
    txn: &Txn<'_>,
    targets: &[(ParsedObjectName, Vec<String>)],
) -> Result<SqlResult> {
    let plan_targets: Vec<(TableId, Vec<String>)> = if targets.is_empty() {
        txn.live_tables()
            .into_iter()
            .map(|def| (def.id, Vec::new()))
            .collect()
    } else {
        let mut out = Vec::with_capacity(targets.len());
        for (tbl_name, cols) in targets {
            let tid = resolve_table(txn, tbl_name)?;
            out.push((tid, cols.clone()));
        }
        out
    };

    let stmt_rc = txn.statement();
    let rc: &dyn Resources = stmt_rc.get();
    for (table_id, requested_cols) in plan_targets {
        rc.check_cancel()?;
        let def = txn.table_def(table_id)?;
        // Validate any explicitly named columns (matching PostgreSQL `42703` on missing column).
        let mut requested_ids: Vec<ColumnId> = Vec::new();
        for name in &requested_cols {
            let found = def
                .columns
                .iter()
                .enumerate()
                .find(|(_, c)| c.name.eq_ignore_ascii_case(name))
                .map(|(i, _)| ColumnId::new(u16::try_from(i).unwrap_or(u16::MAX)));
            match found {
                Some(cid) => {
                    if !requested_ids.contains(&cid) {
                        requested_ids.push(cid);
                    }
                }
                None => {
                    return Err(Error::UnknownColumnName { name: name.clone() });
                }
            }
        }

        let json_cols: Vec<ColumnId> = def
            .columns
            .iter()
            .enumerate()
            .filter_map(|(i, c)| {
                if c.data_type != DataType::Json {
                    return None;
                }
                let cid = ColumnId::new(u16::try_from(i).unwrap_or(u16::MAX));
                if requested_ids.is_empty() || requested_ids.contains(&cid) {
                    Some(cid)
                } else {
                    None
                }
            })
            .collect();

        if json_cols.is_empty() {
            continue;
        }

        let mut builders: Vec<JsonbPathStatsBuilder> = (0..json_cols.len())
            .map(|_| JsonbPathStatsBuilder::new())
            .collect();
        let mut held = Reservation::new(rc);
        let filters = ScanFilters::default();
        let batches = <Txn<'_> as Storage>::scan(txn, table_id, &json_cols, &filters)?;
        for batch in batches {
            rc.check_cancel()?;
            let batch = batch?;
            let nrows = batch.row_ids.len();
            for (ci, col) in batch.columns.iter().enumerate() {
                let b = &mut builders[ci];
                for r in 0..nrows {
                    match col.get(r) {
                        Value::Json(j) => b.push_json(j.as_str(), rc)?,
                        Value::Null => b.push_null(),
                        _ => b.push_null(),
                    }
                }
            }
            if rc.metered() {
                let total_bytes: usize = builders
                    .iter()
                    .map(JsonbPathStatsBuilder::approx_bytes)
                    .fold(0usize, usize::saturating_add);
                if total_bytes > held.bytes() {
                    held.grow(total_bytes - held.bytes())?;
                }
            }
        }
        drop(held);

        for (cid, builder) in json_cols.into_iter().zip(builders) {
            txn.set_jsonb_path_stats(table_id, cid, Arc::new(builder.finish()));
        }
    }

    Ok(SqlResult::Ddl)
}
