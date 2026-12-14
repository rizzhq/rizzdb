//! Physical-plan optimizer rules unifying PK, FTS, and JSON access-path accelerations
//! (`ADR-0062`).
//!
//! Instead of bypassing the planner directly off unbound ASTs, access-path accelerations register
//! as ordered [`PhysicalOptimizerRule`] implementations lowering into [`SqlPhysicalPlan`] and
//! validated by [`super::sanity_checker::verify_sql_physical_plan`].

use rizzdb_core::{ColumnId, DataType, KeyRange, Result, TableDef, TableId, Value};
use rizzdb_sql::SelectStmt;

use crate::reader::Reader;
use crate::sql::fts_pushdown::FtsSelectPlan;
use crate::sql::json_pushdown::JsonSubcolPlan;

use super::sanity_checker::verify_sql_physical_plan;

/// Lowered physical access-path plan for SQL queries produced by [`PhysicalOptimizer`].
pub(crate) enum SqlPhysicalPlan {
    /// Single-column primary-key point lookup (`WHERE pk = key`).
    PkPoint {
        /// Target table id.
        table_id: TableId,
        /// Snapshot table definition.
        def: std::sync::Arc<TableDef>,
        /// Resolved primary-key value (`Value::Null` yields 0 rows).
        key: Value,
        /// Projected columns `(col_id, output_name, data_type)`.
        projection: Vec<(ColumnId, String, DataType)>,
        /// Output schema `(output_name, data_type)`.
        schema: Vec<(String, DataType)>,
        /// True when `LIMIT 0` short-circuits storage reads.
        limit_zero: bool,
    },
    /// Single-column primary-key `IN` list (`WHERE pk IN (k1, k2, ...)`).
    PkInList {
        /// Target table id.
        table_id: TableId,
        /// Snapshot table definition.
        def: std::sync::Arc<TableDef>,
        /// Distinct non-null keys in ascending order.
        keys: Vec<Value>,
        /// Projected columns `(col_id, output_name, data_type)`.
        projection: Vec<(ColumnId, String, DataType)>,
        /// Output schema `(output_name, data_type)`.
        schema: Vec<(String, DataType)>,
        /// True when `LIMIT 0` short-circuits storage reads.
        limit_zero: bool,
    },
    /// Single-column primary-key range scan (`WHERE pk >= lo AND pk < hi [ORDER BY pk ASC]`).
    PkRange {
        /// Target table id.
        table_id: TableId,
        /// Snapshot table definition.
        def: std::sync::Arc<TableDef>,
        /// Encoded primary-key range.
        range: KeyRange,
        /// Projected columns `(col_id, output_name, data_type)`.
        projection: Vec<(ColumnId, String, DataType)>,
        /// Output schema `(output_name, data_type)`.
        schema: Vec<(String, DataType)>,
        /// Optional `LIMIT`.
        limit: Option<usize>,
        /// `OFFSET` (0 if omitted).
        offset: usize,
    },
    /// Full-text search (`FTS_MATCH` / `MATCH ... AGAINST` / `BM25` Block-Max WAND Top-K).
    FtsPushdown {
        /// Lowered FTS access plan.
        plan: Box<FtsSelectPlan>,
    },
    /// JSON bitmap or shredded-subcolumn scan pushdown.
    JsonBitmapScan {
        /// Lowered JSON subcolumn / bitmap scan plan.
        plan: Box<JsonSubcolPlan>,
    },
    /// JSON bitmap or shredded-subcolumn aggregate pushdown.
    JsonBitmapAgg {
        /// Lowered JSON subcolumn / bitmap aggregate plan.
        plan: Box<JsonSubcolPlan>,
    },
    /// No specialized access-path rule matched; continue with generic logical/physical execution.
    Generic,
}

impl SqlPhysicalPlan {
    /// Human-readable physical operator name for diagnostics and tests.
    #[must_use]
    pub(crate) fn kind_name(&self) -> &'static str {
        match self {
            Self::PkPoint { .. } => "PkPoint",
            Self::PkInList { .. } => "PkInList",
            Self::PkRange { .. } => "PkRange",
            Self::FtsPushdown { .. } => "FtsPushdown",
            Self::JsonBitmapScan { .. } => "JsonBitmapScan",
            Self::JsonBitmapAgg { .. } => "JsonBitmapAgg",
            Self::Generic => "Generic",
        }
    }
}

/// Mode requested by the caller when running [`PhysicalOptimizer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OptimizeTarget {
    /// Full-text search access-path rules.
    Fts,
    /// JSON bitmap / shredded-subcolumn scan rules.
    JsonScan,
    /// JSON bitmap / shredded-subcolumn aggregate rules.
    JsonAgg,
}

/// One physical optimization rule lowering a [`SelectStmt`] into a specialized
/// [`SqlPhysicalPlan`].
pub(crate) trait PhysicalOptimizerRule<R: Reader> {
    /// Rule name for diagnostics.
    fn name(&self) -> &'static str;

    /// Attempts to refine `plan` using `reader` and `select`. Rules that do not apply return
    /// `Ok(plan)` unchanged.
    fn optimize(
        &self,
        reader: &R,
        select: &SelectStmt,
        plan: SqlPhysicalPlan,
    ) -> Result<SqlPhysicalPlan>;
}

/// Rule lowering single-table `FTS_MATCH` / `BM25` Block-Max WAND queries into
/// [`SqlPhysicalPlan::FtsPushdown`].
pub(crate) struct FtsPushdownRule;

impl<R: Reader> PhysicalOptimizerRule<R> for FtsPushdownRule {
    fn name(&self) -> &'static str {
        "fts_pushdown"
    }

    fn optimize(
        &self,
        reader: &R,
        select: &SelectStmt,
        plan: SqlPhysicalPlan,
    ) -> Result<SqlPhysicalPlan> {
        if !matches!(plan, SqlPhysicalPlan::Generic) {
            return Ok(plan);
        }
        match crate::sql::fts_pushdown::plan_fts_select(reader, select)? {
            Some(fts_plan) => Ok(SqlPhysicalPlan::FtsPushdown {
                plan: Box::new(fts_plan),
            }),
            None => Ok(plan),
        }
    }
}

/// Rule lowering single-table JSON bitmap / shredded subcolumn scan queries into
/// [`SqlPhysicalPlan::JsonBitmapScan`].
pub(crate) struct JsonBitmapScanRule;

impl<R: Reader> PhysicalOptimizerRule<R> for JsonBitmapScanRule {
    fn name(&self) -> &'static str {
        "json_bitmap_scan"
    }

    fn optimize(
        &self,
        reader: &R,
        select: &SelectStmt,
        plan: SqlPhysicalPlan,
    ) -> Result<SqlPhysicalPlan> {
        if !matches!(plan, SqlPhysicalPlan::Generic) {
            return Ok(plan);
        }
        match crate::sql::json_pushdown::plan_json_subcol_scan(reader, select)? {
            Some(jp) => Ok(SqlPhysicalPlan::JsonBitmapScan { plan: Box::new(jp) }),
            None => Ok(plan),
        }
    }
}

/// Rule lowering single-table JSON bitmap / shredded subcolumn aggregate queries into
/// [`SqlPhysicalPlan::JsonBitmapAgg`].
pub(crate) struct JsonBitmapAggRule;

impl<R: Reader> PhysicalOptimizerRule<R> for JsonBitmapAggRule {
    fn name(&self) -> &'static str {
        "json_bitmap_agg"
    }

    fn optimize(
        &self,
        reader: &R,
        select: &SelectStmt,
        plan: SqlPhysicalPlan,
    ) -> Result<SqlPhysicalPlan> {
        if !matches!(plan, SqlPhysicalPlan::Generic) {
            return Ok(plan);
        }
        match crate::sql::json_pushdown::plan_json_subcol_agg(reader, select)? {
            Some(jp) => Ok(SqlPhysicalPlan::JsonBitmapAgg { plan: Box::new(jp) }),
            None => Ok(plan),
        }
    }
}

/// Runs the registered physical-optimizer rules for `target`, then validates the resulting
/// [`SqlPhysicalPlan`] with [`verify_sql_physical_plan`] in debug/test builds (or unconditionally
/// when `verify_always` is `true`).
pub(crate) fn optimize_sql_physical<R: Reader>(
    reader: &R,
    select: &SelectStmt,
    target: OptimizeTarget,
    verify_always: bool,
) -> Result<SqlPhysicalPlan> {
    crate::budget::check_cancel()?;
    let (rule_name, plan) = match target {
        OptimizeTarget::Fts => (
            <FtsPushdownRule as PhysicalOptimizerRule<R>>::name(&FtsPushdownRule),
            FtsPushdownRule.optimize(reader, select, SqlPhysicalPlan::Generic)?,
        ),
        OptimizeTarget::JsonScan => (
            <JsonBitmapScanRule as PhysicalOptimizerRule<R>>::name(&JsonBitmapScanRule),
            JsonBitmapScanRule.optimize(reader, select, SqlPhysicalPlan::Generic)?,
        ),
        OptimizeTarget::JsonAgg => (
            <JsonBitmapAggRule as PhysicalOptimizerRule<R>>::name(&JsonBitmapAggRule),
            JsonBitmapAggRule.optimize(reader, select, SqlPhysicalPlan::Generic)?,
        ),
    };
    if cfg!(debug_assertions) || verify_always {
        verify_sql_physical_plan(&plan).map_err(|err| rizzdb_core::Error::InvalidQuery {
            message: format!(
                "rule {rule_name} produced invalid {} plan: {err}",
                plan.kind_name()
            ),
        })?;
    }
    Ok(plan)
}

/// Validates a pre-lowered [`SqlPhysicalPlan`] (such as a parameterized PK point/range/`IN` plan
/// built from `PreparedSql`'s fast-path template) with `check_cancel()` and `sanity_checker`.
#[inline]
pub(crate) fn finalize_sql_physical_plan(plan: SqlPhysicalPlan) -> Result<SqlPhysicalPlan> {
    crate::budget::check_cancel()?;
    #[cfg(debug_assertions)]
    verify_sql_physical_plan(&plan)?;
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::{SqlResult, execute_sql, prepare_sql};
    use rizzdb_core::Error;
    use rizzdb_sql::{Statement, parse_sql};
    use rizzdb_txn::{Engine, EngineConfig};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn physical_optimizer_rules_lower_fts_and_json_and_pass_sanity_checker() {
        let engine = Engine::create(
            Arc::new(rizzdb_log::SimVfs::new(0x6B98)),
            EngineConfig::default(),
        )
        .unwrap();
        execute_sql(
            &engine,
            "CREATE TABLE docs (id INT PRIMARY KEY, title TEXT, meta JSON)",
        )
        .unwrap();
        execute_sql(&engine, "CREATE FULLTEXT INDEX idx_docs_ft ON docs (title)").unwrap();
        execute_sql(
            &engine,
            "CREATE INDEX idx_docs_meta ON docs USING BITMAP (meta)",
        )
        .unwrap();
        execute_sql(
            &engine,
            r#"INSERT INTO docs VALUES
               (1, 'rust database engine', '{"brand":"acme","price":10}'),
               (2, 'fast wifi router', '{"brand":"beta","price":25}')"#,
        )
        .unwrap();

        let ro = engine.begin_read_only();
        let Statement::Select(fts_sel) = parse_sql(
            "SELECT id, BM25() AS score FROM docs \
             WHERE MATCH(title) AGAINST ('rust') ORDER BY score DESC LIMIT 5",
        )
        .unwrap() else {
            panic!("expected SELECT");
        };
        let fts_plan = optimize_sql_physical(&ro, &fts_sel, OptimizeTarget::Fts, true).unwrap();
        assert_eq!(fts_plan.kind_name(), "FtsPushdown");

        let Statement::Select(json_sel) = parse_sql(
            "SELECT id, JSON_TEXT(meta, '$.brand') AS brand FROM docs \
             WHERE JSON_TEXT(meta, '$.brand') = 'acme'",
        )
        .unwrap() else {
            panic!("expected SELECT");
        };
        let json_plan =
            optimize_sql_physical(&ro, &json_sel, OptimizeTarget::JsonScan, true).unwrap();
        assert_eq!(json_plan.kind_name(), "JsonBitmapScan");

        let Statement::Select(json_agg) = parse_sql(
            "SELECT JSON_TEXT(meta, '$.brand'), COUNT(*) FROM docs \
             WHERE JSON_TEXT(meta, '$.brand') = 'acme' GROUP BY JSON_TEXT(meta, '$.brand')",
        )
        .unwrap() else {
            panic!("expected SELECT");
        };
        let agg_plan =
            optimize_sql_physical(&ro, &json_agg, OptimizeTarget::JsonAgg, true).unwrap();
        assert_eq!(agg_plan.kind_name(), "JsonBitmapAgg");

        // PK point/range/IN prepared fast paths respect cancellation and output aliases uniformly.
        let prep_pt = prepare_sql("SELECT title AS t FROM docs WHERE id = $1").unwrap();
        let SqlResult::Query(rs) = prep_pt.execute(&engine, &[Value::Int64(1)]).unwrap() else {
            panic!("expected query");
        };
        assert_eq!(rs.columns()[0].0, "t");
        assert_eq!(
            rs.to_rows(),
            vec![vec![Value::text("rust database engine")]]
        );

        // Cancelled query control must abort PK fast-path cleanly via finalize_sql_physical_plan.
        let cancelled = Arc::new(AtomicBool::new(true));
        let err = crate::budget::with_query_control(None, Some(cancelled), || {
            prep_pt.execute(&engine, &[Value::Int64(1)])
        });
        assert!(matches!(err, Err(Error::QueryCancelled { .. })));
    }
}
