//! `sqllogictest`-style SQL frontend corpus: DDL, DML, transactions, 3VL predicates,
//! typed literals (`DECIMAL`, `DATE`, `TIMESTAMP`, `JSON`), aggregates, `ORDER BY`/`LIMIT`,
//! `EXPLAIN [LOGICAL]`, all four `JOIN` kinds, 3-way e-shop analytical queries, recursion-depth
//! and type-error guards, and differential checks against `rizzdb-model`.

use rizzdb_core::Value;
use rizzdb_query::{SqlResult, execute_sql};
use rizzdb_txn::Engine;

mod aggregates;
mod alter_table_ctas_ro;
mod catalog_deps_and_binder_arity;
mod catalog_expr_binding;
mod correlated_bound;
mod ddl_dml;
mod ddl_fetch_comment;
mod expressions_cte;
mod fts;
mod joined_dml;
mod joins;
mod json_facets;
mod jsonb_agg_spill;
mod jsonb_stats;
mod keyless;
mod lateral;
mod ordered_index;
mod ordered_set_spill;
mod partial_and_expr_indexes;
mod pk_pushdown;
mod pre_agg_join_and_blob_oracle;
mod row_distinct_on;
mod scope_limits;
mod scope_table;
mod spill;
mod structured_names;
mod subquery_and_setop_oracle;
mod type_integrity_and_planner_oracle;

/// `f` as the statement `st` (ADR-0080).
fn under<T>(
    st: std::sync::Arc<rizzdb_query::Statement>,
    f: impl FnOnce(&std::sync::Arc<rizzdb_query::Statement>) -> rizzdb_core::Result<T>,
) -> rizzdb_core::Result<T> {
    f(&st)
}

fn query_rows(engine: &Engine, sql: &str) -> Vec<Vec<Value>> {
    match execute_sql(engine, sql).unwrap_or_else(|e| panic!("SQL failed: {sql}\nerror: {e}")) {
        SqlResult::Query(rs) => rs.to_rows(),
        other => panic!("expected Query for {sql}, got {other:?}"),
    }
}

/// Waits until every ordered index on `table` has completed its async background build (`IndexReady`).
fn wait_ordered_indexes_ready(engine: &Engine, table: &str) {
    let ro = engine.begin_read_only();
    let tid = ro
        .table(&rizzdb_core::ObjectName::in_public(table))
        .unwrap_or_else(|e| panic!("unknown table {table:?}: {e}"));
    let ids: Vec<_> = ro
        .indexes_of(tid)
        .into_iter()
        .filter(|i| i.is_ordered())
        .map(|i| i.id)
        .collect();
    drop(ro);
    for id in ids {
        engine
            .wait_index_ready(id, std::time::Duration::from_secs(10))
            .unwrap_or_else(|e| panic!("index {id:?} on {table:?} failed to become ready: {e}"));
    }
}
