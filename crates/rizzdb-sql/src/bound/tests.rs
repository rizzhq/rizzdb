use super::*;
use crate::ir::{ExprType, TypedExpr};
use alloc::sync::Arc;
use rizzdb_core::{ColumnDef, ColumnId, Error, TableDef, TableId, TableStorage};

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
            name: rizzdb_core::ObjectName::in_public("t"),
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
    fn table_id(&self, name: &rizzdb_core::ParsedObjectName) -> Result<TableId> {
        if name.schema.as_deref().is_none_or(|s| s == "public") && name.name == "t" {
            Ok(TableId::new(1))
        } else {
            Err(Error::UnknownTableName {
                name: name.display_sql(),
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
        fn table_id(&self, name: &rizzdb_core::ParsedObjectName) -> Result<TableId> {
            self.base.table_id(name)
        }
        fn table_def(&self, table: TableId) -> Result<Arc<TableDef>> {
            self.base.table_def(table)
        }
        fn resolve_relation(
            &self,
            name: &rizzdb_core::ParsedObjectName,
        ) -> Result<crate::ResolvedRelation> {
            if name.schema.as_deref().is_none_or(|s| s == "public") && name.name == "v" {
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
            name: rizzdb_core::ObjectName::in_public("v"),
            sql:
                "SELECT id, CASE WHEN id > 0 THEN 1 ELSE 1.5 END AS c, COALESCE(1, 2.5) AS d FROM t"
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
    let parsed_gb = parse("SELECT o.id, (SELECT i.id FROM t i GROUP BY o.id) FROM t o").unwrap();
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

#[test]
fn view_sequence_capture_qualifies_ir_literals() {
    struct SeqCat(OneTable);
    impl CatalogLookup for SeqCat {
        fn table_id(&self, name: &rizzdb_core::ParsedObjectName) -> Result<TableId> {
            self.0.table_id(name)
        }
        fn table_def(&self, table: TableId) -> Result<Arc<TableDef>> {
            self.0.table_def(table)
        }
        fn resolve_sequence(
            &self,
            name: &rizzdb_core::ParsedObjectName,
        ) -> Option<Arc<rizzdb_core::SequenceDef>> {
            if name.schema.is_none() && name.name == "my_seq" {
                let mut seq = rizzdb_core::SequenceDef::new_default(
                    rizzdb_core::ObjectName::new("app", "my_seq"),
                    DataType::Int64,
                    None,
                    None,
                )
                .expect("valid seq");
                seq.id = rizzdb_core::SequenceId::new(42);
                Some(Arc::new(seq))
            } else {
                None
            }
        }
    }

    let cat = SeqCat(OneTable::new());
    for (sql, expected) in [
        ("SELECT nextval('my_seq')", "SELECT nextval('app.my_seq')"),
        (
            "SELECT nextval('my_seq'::regclass)",
            "SELECT nextval('app.my_seq'::regclass)",
        ),
        (
            "SELECT currval(CAST('my_seq' AS regclass))",
            "SELECT currval(CAST('app.my_seq' AS regclass))",
        ),
        (
            "SELECT setval(('my_seq'), 5)",
            "SELECT setval(('app.my_seq'), 5)",
        ),
    ] {
        let (_, expanded, deps) = bind_view_definition(sql, &cat).unwrap();
        assert_eq!(expanded, expected, "sql={sql}");
        assert!(
            deps.iter().any(|d| matches!(
                d,
                rizzdb_core::ViewDep::Sequence { id }
                    if *id == rizzdb_core::SequenceId::new(42)
            )),
            "expected Sequence dep for {sql}, got {deps:?}"
        );
    }
}

#[test]
fn reserved_alias_keyword_deltas_match_contract() {
    for kw in [
        "ANTI",
        "CONFLICT",
        "DELETE",
        "DROP",
        "INSERT",
        "TABLESAMPLE",
        "UPDATE",
    ] {
        assert!(crate::parser::is_reserved_table_alias(kw), "{kw}");
    }
    for kw in ["SELECT", "FROM", "WHERE", "LATERAL", "USING", "FOR"] {
        assert!(crate::parser::is_reserved_table_alias(kw), "{kw}");
    }
    assert!(!crate::parser::is_reserved_table_alias("FILTER"));
    assert!(!crate::parser::is_reserved_table_alias("PRECISION"));
    assert!(!crate::parser::is_reserved_table_alias("WITHIN"));
    assert!(!crate::parser::is_reserved_table_alias("key"));
}

#[test]
fn view_dot_in_ident_qualification_and_qualified_update_regression() {
    struct DotCat {
        dotted_tbl: Arc<TableDef>,
        dotted_view: Arc<rizzdb_core::ViewDef>,
        schema_tbl: Arc<TableDef>,
    }
    impl CatalogLookup for DotCat {
        fn table_id(&self, name: &rizzdb_core::ParsedObjectName) -> Result<TableId> {
            match (name.schema.as_deref(), name.name.as_str()) {
                (None | Some("public"), "a.b") => Ok(TableId::new(10)),
                (Some("s"), "t") => Ok(TableId::new(11)),
                _ => Err(Error::UnknownTableName {
                    name: name.display_sql(),
                }),
            }
        }
        fn table_def(&self, table: TableId) -> Result<Arc<TableDef>> {
            if table == TableId::new(10) {
                Ok(self.dotted_tbl.clone())
            } else if table == TableId::new(11) {
                Ok(self.schema_tbl.clone())
            } else {
                Err(Error::UnknownTableName {
                    name: format!("{table:?}"),
                })
            }
        }
        fn view_def(
            &self,
            name: &rizzdb_core::ParsedObjectName,
        ) -> Option<Arc<rizzdb_core::ViewDef>> {
            (name.schema.as_deref().is_none_or(|s| s == "app") && name.name == "v.w")
                .then(|| self.dotted_view.clone())
        }
        fn resolve_relation(
            &self,
            name: &rizzdb_core::ParsedObjectName,
        ) -> Result<crate::ResolvedRelation> {
            if name.schema.as_deref().is_none_or(|s| s == "app") && name.name == "v.w" {
                Ok(crate::ResolvedRelation::View {
                    def: self.dotted_view.clone(),
                    schema: "app".to_owned(),
                })
            } else {
                let id = self.table_id(name)?;
                let schema = if id == TableId::new(10) {
                    "public"
                } else {
                    "s"
                };
                Ok(crate::ResolvedRelation::Table {
                    id,
                    schema: schema.to_owned(),
                })
            }
        }
        fn resolve_sequence(
            &self,
            name: &rizzdb_core::ParsedObjectName,
        ) -> Option<Arc<rizzdb_core::SequenceDef>> {
            let (id, obj) = match (name.schema.as_deref(), name.name.as_str()) {
                (None | Some("public"), "a.b") => (
                    rizzdb_core::SequenceId::new(1),
                    rizzdb_core::ObjectName::in_public("a.b"),
                ),
                (Some("s"), "a.b") => (
                    rizzdb_core::SequenceId::new(2),
                    rizzdb_core::ObjectName::new("s", "a.b"),
                ),
                _ => return None,
            };
            let mut seq = rizzdb_core::SequenceDef::new_default(obj, DataType::Int64, None, None)
                .expect("valid seq");
            seq.id = id;
            Some(Arc::new(seq))
        }
    }

    let col = |name: &str, data_type| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: true,
    };
    let cat = DotCat {
        dotted_tbl: Arc::new(TableDef {
            id: TableId::new(10),
            name: rizzdb_core::ObjectName::in_public("a.b"),
            columns: vec![col("id", DataType::Int64)],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: None,
            storage: TableStorage::Lsm,
            evolution: Default::default(),
            constraints: Default::default(),
        }),
        dotted_view: Arc::new(rizzdb_core::ViewDef {
            name: rizzdb_core::ObjectName::new("app", "v.w"),
            sql: r#"SELECT id FROM "a.b""#.to_owned(),
            columns: vec![("id".to_owned(), DataType::Int64)],
            deps: Vec::new(),
        }),
        schema_tbl: Arc::new(TableDef {
            id: TableId::new(11),
            name: rizzdb_core::ObjectName::new("s", "t"),
            columns: vec![col("x", DataType::Int64)],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: None,
            storage: TableStorage::Lsm,
            evolution: Default::default(),
            constraints: Default::default(),
        }),
    };

    let (_, expanded_tbl, _) = bind_view_definition(r#"SELECT id FROM "a.b""#, &cat).unwrap();
    assert_eq!(expanded_tbl, r#"SELECT id FROM "public"."a.b""#);

    let (_, expanded_view, _) = bind_view_definition(r#"SELECT id FROM "v.w""#, &cat).unwrap();
    assert_eq!(expanded_view, r#"SELECT id FROM "app"."v.w""#);

    let (_, expanded_seq, _) = bind_view_definition(r#"SELECT nextval('"a.b"')"#, &cat).unwrap();
    assert_eq!(expanded_seq, r#"SELECT nextval('public."a.b"')"#);

    let (_, expanded_qseq, _) = bind_view_definition(r#"SELECT nextval('s."a.b"')"#, &cat).unwrap();
    assert_eq!(expanded_qseq, r#"SELECT nextval('s."a.b"')"#);

    let parsed_upd = parse("UPDATE s.t SET x = 1 WHERE t.x = 1").unwrap();
    assert!(bind(&parsed_upd, &cat, &[]).is_ok());
}
