//! Pure SQL frontend: lexer, parser, metadata describer, and the binder to the typed IR.
//!
//! Depends solely on `rizzdb-core` (never on `rizzdb-txn`, `TableReader`, or sidecar index stores;
//! ADR-0041) so SQL parsing, binding, and logical lowering stay decoupled from physical storage
//! and execution.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

#[cfg(not(feature = "std"))]
pub(crate) mod alloc_prelude {
    pub use alloc::borrow::ToOwned;
    pub use alloc::boxed::Box;
    pub use alloc::string::{String, ToString};
    pub use alloc::vec::Vec;
    pub use alloc::{format, vec};
}

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

pub mod bound;
pub mod coercion;
pub mod describe;
mod estimate;
pub mod grouping;
pub mod ir;
pub(crate) mod lexer;
pub mod limits;
mod parser;
pub mod row_bind;
pub mod scanner;
pub mod utility;

use rizzdb_core::ast::{BoundExpr, InList};
use rizzdb_core::{Result, TableDef, TableId, Value};

pub use bound::{
    BoundAssign, BoundDelete, BoundInsert, BoundInsertSource, BoundMultiAssign, BoundOnConflict,
    BoundQuery, BoundStatement, BoundUpdate, Parsed, StatementKind, bind, bind_view_definition,
    check_final_types, parse, parse_with_token_limit,
};
pub use coercion::TypeCoercer;
pub use describe::{PreparedDescription, agg_output_type};
pub use grouping::{AggregatePlan, PlanAgg};
pub use ir::{
    BindMode, BindScope, BoundCte, BoundFrom, BoundJoin, BoundOrderItem, BoundOrderTarget,
    BoundProjection, BoundRowLock, BoundSelect, BoundUnionBranch, BoundWindowOrder,
    BoundWindowSpec, ColumnBinding, CteMaterialized, ExprType, JoinKind, JoinedItem, ScopeEntry,
    ScopeId, SetOp, SlotId, SqlBinder, TypedExpr, VOLATILE_FUNC_NAMES, WindowFrame,
    WindowFrameBound, WindowFrameUnits, WindowFunc, contains_srf, contains_window, is_srf_func,
    is_volatile_func, resolve_flat, resolve_named,
};
pub use limits::Limit;
/// The arithmetic operator of [`TypedExpr::BinOp`].
pub use parser::SqlArithOp;
/// A column name as written, and the value set of an `IN` list, as the typed IR holds them.
pub use parser::{ColRef, InValueSet, OverridingKind};

/// Result of resolving a relation name in `search_path` order across both base tables and views.
#[derive(Clone, Debug)]
pub enum ResolvedRelation {
    /// A base table or system catalog view, with its canonical schema name.
    Table {
        /// Resolved table identifier.
        id: TableId,
        /// Canonical schema name (`"public"`, user schema, `"pg_catalog"`, or `"information_schema"`).
        schema: String,
    },
    /// A persisted user view, with its canonical schema name.
    View {
        /// Resolved view definition.
        def: alloc::sync::Arc<rizzdb_core::ViewDef>,
        /// Canonical schema name (`"public"` or user schema).
        schema: String,
    },
}

/// Minimal catalog metadata seam consumed by the SQL binder, describer, and logical planner.
///
/// Implemented by `rizzdb-query`'s `Reader` types; keeps `rizzdb-sql` strictly below storage and
/// transaction crates (ADR-0041).
pub trait CatalogLookup {
    /// Resolves a table name to its [`TableId`].
    fn table_id(&self, name: &str) -> Result<TableId>;
    /// Returns the snapshot's [`TableDef`] for `table`.
    fn table_def(&self, table: TableId) -> Result<alloc::sync::Arc<TableDef>>;
    /// Returns the snapshot's [`rizzdb_core::ViewDef`] for `name`, if one exists.
    fn view_def(&self, _name: &str) -> Option<alloc::sync::Arc<rizzdb_core::ViewDef>> {
        None
    }
    /// Cooperative cancellation hook polled by [`SqlBinder`] during view expansion and binding.
    fn check_cancel(&self) -> Result<()> {
        Ok(())
    }

    /// Resolves `name` schema-by-schema across both base tables and user views in `search_path`
    /// order so a view in an earlier schema shadows a table in a later schema.
    fn resolve_relation(&self, name: &str) -> Result<ResolvedRelation> {
        match self.table_id(name) {
            Ok(id) => {
                let def = self.table_def(id)?;
                let (schema, _) = rizzdb_core::split_schema_name(&def.name);
                Ok(ResolvedRelation::Table {
                    id,
                    schema: schema.to_owned(),
                })
            }
            Err(rizzdb_core::Error::UnknownTableName { .. }) => match self.view_def(name) {
                Some(def) => {
                    let schema = rizzdb_core::split_schema_name(&def.name).0.to_owned();
                    Ok(ResolvedRelation::View { def, schema })
                }
                None => Err(rizzdb_core::Error::UnknownTableName {
                    name: name.to_owned(),
                }),
            },
            Err(e) => Err(e),
        }
    }
    /// Resolves `name` (unqualified via `search_path` or schema-qualified) to its canonical
    /// `(schema, bare_name)` pair if it names a live sequence.
    fn resolve_sequence(&self, _name: &str) -> Option<(String, String)> {
        None
    }
    /// Resolves `name` (unqualified via `search_path` or schema-qualified) to a live user-defined
    /// enum type definition (`ADR-0130`).
    fn resolve_enum(&self, _name: &str) -> Option<alloc::sync::Arc<rizzdb_core::EnumDef>> {
        None
    }
    /// Looks up a user-defined enum definition by its stable [`rizzdb_core::EnumTypeId`]
    /// (`ADR-0130`).
    fn enum_def(
        &self,
        _id: rizzdb_core::EnumTypeId,
    ) -> Option<alloc::sync::Arc<rizzdb_core::EnumDef>> {
        None
    }
}

/// Unconditionally double-quotes a SQL identifier, escaping embedded `"` as `""` (`ADR-0105`).
#[must_use]
pub fn quote_sql_ident(ident: &str) -> String {
    let mut out = String::with_capacity(ident.len() + 2);
    out.push('"');
    for ch in ident.chars() {
        if ch == '"' {
            out.push('"');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

/// Formats a SQL identifier using PostgreSQL `quote_identifier` rules: unquoted when non-empty,
/// matching `[a-z_][a-z0-9_]*`, and not a reserved SQL keyword; otherwise double-quoted via
/// [`quote_sql_ident`] (`ADR-0105`).
#[must_use]
pub fn quote_sql_ident_if_needed(ident: &str) -> String {
    let bytes = ident.as_bytes();
    let is_niladic_keyword = matches!(
        ident,
        "current_timestamp"
            | "current_date"
            | "current_time"
            | "current_user"
            | "session_user"
            | "current_schema"
            | "current_catalog"
            | "current_role"
            | "localtime"
            | "localtimestamp"
            | "user"
    );
    let simple = bytes
        .first()
        .is_some_and(|&b| b.is_ascii_lowercase() || b == b'_')
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && !is_niladic_keyword
        && !parser::is_reserved_table_alias(ident);
    if simple {
        ident.to_owned()
    } else {
        quote_sql_ident(ident)
    }
}

/// Formats an unconditionally double-quoted `schema.name` reference (`ADR-0105`).
#[must_use]
pub fn quote_qualified_ident(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_sql_ident(schema), quote_sql_ident(name))
}

/// Formats a `schema.name` reference quoting each component only when needed per PostgreSQL
/// `quote_identifier` rules (`ADR-0105`).
#[must_use]
pub fn quote_qualified_ident_if_needed(schema: &str, name: &str) -> String {
    format!(
        "{}.{}",
        quote_sql_ident_if_needed(schema),
        quote_sql_ident_if_needed(name)
    )
}

/// Formats a canonical table name (`"tbl"` or `"schema.tbl"`) as unconditionally double-quoted SQL
/// (`ADR-0105`).
#[must_use]
pub fn quote_sql_table_ref(raw: &str) -> String {
    if let Some((schema, table)) = raw.split_once('.') {
        quote_qualified_ident(schema, table)
    } else {
        quote_sql_ident(raw)
    }
}

/// Folds a list of boolean conjuncts into one `AND` expression (`None` if empty), as a balanced
/// tree in their order, so its height grows with the logarithm of their number.
// recursion-bounded: halves input length per call (depth <= ceil(log2(N)) <= 64)
pub fn combine_conjuncts(mut exprs: Vec<BoundExpr>) -> Option<BoundExpr> {
    match exprs.len() {
        0 => None,
        1 => exprs.pop(),
        n => {
            let right = exprs.split_off(n.div_ceil(2));
            let (left, right) = (combine_conjuncts(exprs)?, combine_conjuncts(right)?);
            Some(BoundExpr::And(Box::new(left), Box::new(right)))
        }
    }
}

/// [`combine_conjuncts`] for bound expressions: a balanced `AND` of `exprs`, so a long list
/// of conjuncts stays within [`Limit::TreeDepth`] for every recursive walk (ADR-0066).
// recursion-bounded: halves input length per call (depth <= ceil(log2(N)) <= 64)
pub fn combine_typed_conjuncts(mut exprs: Vec<TypedExpr>) -> Option<TypedExpr> {
    match exprs.len() {
        0 => None,
        1 => exprs.pop(),
        n => {
            let right = exprs.split_off(n.div_ceil(2));
            let (left, right) = (
                combine_typed_conjuncts(exprs)?,
                combine_typed_conjuncts(right)?,
            );
            Some(TypedExpr::And(Box::new(left), Box::new(right)))
        }
    }
}

/// Formats a literal [`Value`] for `EXPLAIN` output.
pub fn literal_text(v: &Value) -> String {
    v.literal_text()
}

/// Formats a [`BoundExpr`] for `EXPLAIN` output using `def`'s column names.
// recursion-bounded: BoundExpr height is bounded by parser Limit::TreeDepth / bind DepthBudget
pub fn expr_text(def: &TableDef, e: &BoundExpr) -> String {
    let x = |e: &BoundExpr| expr_text(def, e);
    match e {
        BoundExpr::Column(c, _) => def.columns[c.index()].name.clone(),
        BoundExpr::Literal(v) => literal_text(v),
        BoundExpr::Cmp(op, a, b) => format!("({} {} {})", x(a), op.symbol(), x(b)),
        BoundExpr::And(a, b) => format!("({} AND {})", x(a), x(b)),
        BoundExpr::Or(a, b) => format!("({} OR {})", x(a), x(b)),
        BoundExpr::Not(a) => format!("(NOT {})", x(a)),
        BoundExpr::IsNull(a) => format!("({} IS NULL)", x(a)),
        BoundExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            let op = if *negated { "NOT LIKE" } else { "LIKE" };
            format!("({} {op} {})", x(expr), x(pattern))
        }
        BoundExpr::InList(list) => {
            let shown = InList::SHOWN;
            let mut items: Vec<String> =
                list.values().iter().take(shown).map(literal_text).collect();
            if list.has_null() {
                items.push("NULL".to_owned());
            }
            if list.values().len() > shown {
                items.push(format!("... {} values", list.values().len()));
            }
            format!(
                "({} IN ({}))",
                def.columns[list.column().index()].name,
                items.join(", ")
            )
        }
    }
}

/// Baseline SQL frontend corpus seeds covering DDL, DML, joins, CTEs, subqueries, aggregates,
/// mixed-scale decimals, JSON dot-path rewrites, FTS `MATCH` / `BM25`, and maintenance commands.
#[doc(hidden)]
pub fn seed_corpus_sql() -> Vec<(&'static str, Vec<u8>)> {
    let queries: &[(&str, &str)] = &[
        (
            "select_join_cte",
            "WITH top_orders AS (SELECT item_id, SUM(total) AS s FROM orders WHERE org = $1 GROUP BY item_id HAVING COUNT(*) >= 1) \
             SELECT i.id, i.cat, COALESCE(i.price, i.tax, 0.00), CASE WHEN i.active THEN t.s ELSE NULLIF(i.qty, 0) END \
             FROM items i LEFT JOIN top_orders t ON i.id = t.item_id WHERE i.payload.brand = 'acme' ORDER BY 1 DESC LIMIT 10 OFFSET 2",
        ),
        (
            "select_subqueries_fts",
            "EXPLAIN SELECT id, BM25(cat, 'wifi router') AS rank FROM items \
             WHERE MATCH(cat) AGAINST ('wifi router') AND id IN (SELECT item_id FROM orders WHERE total > 12.50) \
             AND EXISTS (SELECT 1 FROM orders o WHERE o.item_id = items.id) ORDER BY rank DESC LIMIT 5",
        ),
        (
            "ddl_create_alter",
            "CREATE TABLE metrics (ts TIMESTAMP NOT NULL, host TEXT NOT NULL, val FLOAT64, doc JSON, raw BYTES, d DATE, PRIMARY KEY (host, ts))",
        ),
        (
            "dml_insert_params",
            "INSERT INTO items (id, cat, qty, price, active, bonus, payload) VALUES ($1, 'books', 4, 19.95, TRUE, 1, '{\"k\":1}'), (2, NULL, 0, NULL, FALSE, 0, NULL)",
        ),
        (
            "dml_update_delete",
            "UPDATE items SET qty = qty + $1, price = 42.50, cat = 'updated' WHERE id = $2 AND active = TRUE",
        ),
        (
            "maintenance_and_index",
            "CREATE INDEX idx_qty_bands ON items USING BITMAP (qty BANDS (10, 50, 100))",
        ),
        ("checkpoint_stmt", "CHECKPOINT"),
        ("compact_table_stmt", "COMPACT TABLE items"),
        ("view_dag_bomb", "SELECT * FROM v0"),
    ];
    queries
        .iter()
        .map(|(name, sql)| (*name, sql.as_bytes().to_vec()))
        .collect()
}

/// Deterministic in-memory SQL frontend fuzz harness exercising the lexer, parser, metadata
/// describer, JSON dot-path rewriter, and binder over arbitrary bytes.
#[doc(hidden)]
pub fn fuzz_sql_bytes(data: &[u8]) {
    const MAX_FUZZ_SQL_BYTES: usize = 64 * 1024;
    if data.len() > MAX_FUZZ_SQL_BYTES {
        return;
    }
    match core::str::from_utf8(data) {
        Ok(sql) => fuzz_sql_str(sql),
        Err(_) if data.len() <= 4096 => fuzz_sql_str(&String::from_utf8_lossy(data)),
        Err(_) => {}
    }
}

fn fuzz_sql_str(sql: &str) {
    use rizzdb_core::schema::{ColumnDef, Evolution, TableStorage};
    use rizzdb_core::{ColumnId, DataType, Error, Timestamp};

    struct FuzzCatalog {
        items: TableDef,
        orders: TableDef,
        views: rizzdb_core::FxMap<String, alloc::sync::Arc<rizzdb_core::ViewDef>>,
    }

    impl CatalogLookup for FuzzCatalog {
        fn table_id(&self, name: &str) -> Result<TableId> {
            if name.eq_ignore_ascii_case("items") {
                Ok(self.items.id)
            } else if name.eq_ignore_ascii_case("orders") {
                Ok(self.orders.id)
            } else {
                Err(Error::UnknownTableName {
                    name: name.to_owned(),
                })
            }
        }

        fn table_def(&self, table: TableId) -> Result<alloc::sync::Arc<TableDef>> {
            if table == self.items.id {
                Ok(alloc::sync::Arc::new(self.items.clone()))
            } else if table == self.orders.id {
                Ok(alloc::sync::Arc::new(self.orders.clone()))
            } else {
                Err(Error::UnknownTable { table })
            }
        }

        fn view_def(&self, name: &str) -> Option<alloc::sync::Arc<rizzdb_core::ViewDef>> {
            self.views.get(&name.to_ascii_lowercase()).cloned()
        }
    }

    let build_cat = || -> FuzzCatalog {
        let mut items_evo = Evolution::default();
        items_evo
            .dropped
            .insert(ColumnId::new(4), Timestamp::new(5));
        items_evo
            .defaults
            .insert(ColumnId::new(11), Value::Int64(0));
        let items = TableDef {
            id: TableId::new(1),
            name: "items".to_owned(),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "cat".to_owned(),
                    data_type: DataType::Text,
                    nullable: true,
                },
                ColumnDef {
                    name: "qty".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "price".to_owned(),
                    data_type: DataType::decimal(10, 2).expect("valid decimal"),
                    nullable: true,
                },
                ColumnDef {
                    name: "legacy_drop".to_owned(),
                    data_type: DataType::Text,
                    nullable: true,
                },
                ColumnDef {
                    name: "tax".to_owned(),
                    data_type: DataType::decimal(12, 4).expect("valid decimal"),
                    nullable: true,
                },
                ColumnDef {
                    name: "score".to_owned(),
                    data_type: DataType::Float64,
                    nullable: true,
                },
                ColumnDef {
                    name: "active".to_owned(),
                    data_type: DataType::Bool,
                    nullable: false,
                },
                ColumnDef {
                    name: "payload".to_owned(),
                    data_type: DataType::Json,
                    nullable: true,
                },
                ColumnDef {
                    name: "raw".to_owned(),
                    data_type: DataType::Bytes,
                    nullable: true,
                },
                ColumnDef {
                    name: "created".to_owned(),
                    data_type: DataType::from_sql_name("DATE").expect("DATE"),
                    nullable: true,
                },
                ColumnDef {
                    name: "bonus".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "updated".to_owned(),
                    data_type: DataType::from_sql_name("TIMESTAMP").expect("TIMESTAMP"),
                    nullable: true,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: None,
            storage: TableStorage::Lsm,
            evolution: items_evo,
            constraints: Default::default(),
        };
        let orders = TableDef {
            id: TableId::new(2),
            name: "orders".to_owned(),
            columns: vec![
                ColumnDef {
                    name: "org".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "oid".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "item_id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: true,
                },
                ColumnDef {
                    name: "note".to_owned(),
                    data_type: DataType::Text,
                    nullable: true,
                },
                ColumnDef {
                    name: "meta".to_owned(),
                    data_type: DataType::Json,
                    nullable: true,
                },
                ColumnDef {
                    name: "total".to_owned(),
                    data_type: DataType::decimal(14, 3).expect("valid decimal"),
                    nullable: true,
                },
            ],
            primary_key: vec![ColumnId::new(0), ColumnId::new(1)],
            primary_key_index: None,
            storage: TableStorage::Lsm,
            evolution: Evolution::default(),
            constraints: Default::default(),
        };
        let mut views = rizzdb_core::FxMap::new();
        for level in 0..15u32 {
            let name = format!("v{level}");
            let next = format!("v{}", level + 1);
            let sql = format!("SELECT a.id FROM {next} a JOIN {next} b ON a.id = b.id");
            views.insert(
                name.clone(),
                alloc::sync::Arc::new(rizzdb_core::ViewDef {
                    name,
                    sql,
                    columns: vec![("id".to_owned(), DataType::Int64)],
                    deps: Vec::new(),
                }),
            );
        }
        views.insert(
            "v15".to_owned(),
            alloc::sync::Arc::new(rizzdb_core::ViewDef {
                name: "v15".to_owned(),
                sql: "SELECT id FROM items".to_owned(),
                columns: vec![("id".to_owned(), DataType::Int64)],
                deps: Vec::new(),
            }),
        );
        FuzzCatalog {
            items,
            orders,
            views,
        }
    };
    #[cfg(feature = "std")]
    let cat: &FuzzCatalog = {
        static CATALOG: std::sync::OnceLock<FuzzCatalog> = std::sync::OnceLock::new();
        CATALOG.get_or_init(build_cat)
    };
    #[cfg(not(feature = "std"))]
    let cat_owned = build_cat();
    #[cfg(not(feature = "std"))]
    let cat: &FuzzCatalog = &cat_owned;

    if let Ok(parsed) = parse(sql) {
        let _ = describe::describe(cat, &parsed, &[]);
        let _ = describe::describe(cat, &parsed.with_param_count(8), &[]);
        let _ = bind(&parsed, cat, &[]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rizzdb_core::schema::{ColumnDef, Evolution, TableStorage};
    use rizzdb_core::{ColumnId, DataType, Error};

    #[test]
    fn quote_helpers_handle_simple_reserved_mixed_and_embedded_quotes() {
        assert_eq!(quote_sql_ident("users"), "\"users\"");
        assert_eq!(quote_sql_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(quote_sql_ident_if_needed("users"), "users");
        assert_eq!(quote_sql_ident_if_needed("user_id_1"), "user_id_1");
        assert_eq!(quote_sql_ident_if_needed("MixedCase"), "\"MixedCase\"");
        assert_eq!(quote_sql_ident_if_needed("select"), "\"select\"");
        assert_eq!(
            quote_sql_ident_if_needed("current_timestamp"),
            "\"current_timestamp\""
        );
        assert_eq!(
            quote_sql_ident_if_needed("current_date"),
            "\"current_date\""
        );
        assert_eq!(
            quote_sql_ident_if_needed("current_user"),
            "\"current_user\""
        );
        assert_eq!(
            quote_sql_ident_if_needed("session_user"),
            "\"session_user\""
        );
        assert_eq!(
            quote_sql_ident_if_needed("current_schema"),
            "\"current_schema\""
        );
        assert_eq!(quote_sql_ident_if_needed("has space"), "\"has space\"");
        assert_eq!(quote_sql_ident_if_needed("a\"b"), "\"a\"\"b\"");
        assert_eq!(
            quote_qualified_ident_if_needed("public", "users"),
            "public.users"
        );
        assert_eq!(
            quote_qualified_ident_if_needed("My Schema", "order"),
            "\"My Schema\".\"order\""
        );
        assert_eq!(quote_sql_table_ref("public.users"), "\"public\".\"users\"");
        assert_eq!(quote_sql_table_ref("plain"), "\"plain\"");
    }

    #[test]
    fn binder_rejects_exponential_view_dag_and_respects_cancellation() {
        struct DagCatalog {
            base: TableDef,
            views: rizzdb_core::FxMap<String, alloc::sync::Arc<rizzdb_core::ViewDef>>,
        }
        impl CatalogLookup for DagCatalog {
            fn table_id(&self, name: &str) -> Result<TableId> {
                if name.eq_ignore_ascii_case("base") {
                    Ok(self.base.id)
                } else {
                    Err(Error::UnknownTableName {
                        name: name.to_owned(),
                    })
                }
            }
            fn table_def(&self, table: TableId) -> Result<alloc::sync::Arc<TableDef>> {
                if table == self.base.id {
                    Ok(alloc::sync::Arc::new(self.base.clone()))
                } else {
                    Err(Error::UnknownTable { table })
                }
            }
            fn view_def(&self, name: &str) -> Option<alloc::sync::Arc<rizzdb_core::ViewDef>> {
                self.views.get(&name.to_ascii_lowercase()).cloned()
            }
        }

        let base = TableDef {
            id: TableId::new(1),
            name: "base".to_owned(),
            columns: vec![ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            }],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: None,
            storage: TableStorage::Lsm,
            evolution: Evolution::default(),
            constraints: Default::default(),
        };
        let mut views = rizzdb_core::FxMap::new();
        for level in 0..14u32 {
            let name = format!("v{level}");
            let next = format!("v{}", level + 1);
            views.insert(
                name.clone(),
                alloc::sync::Arc::new(rizzdb_core::ViewDef {
                    name,
                    sql: format!("SELECT a.id FROM {next} a JOIN {next} b ON a.id = b.id"),
                    columns: vec![("id".to_owned(), DataType::Int64)],
                    deps: Vec::new(),
                }),
            );
        }
        views.insert(
            "v14".to_owned(),
            alloc::sync::Arc::new(rizzdb_core::ViewDef {
                name: "v14".to_owned(),
                sql: "SELECT id FROM base".to_owned(),
                columns: vec![("id".to_owned(), DataType::Int64)],
                deps: Vec::new(),
            }),
        );
        let cat = DagCatalog { base, views };

        let parsed = parse("SELECT * FROM v0").expect("parse");
        let err = bind(&parsed, &cat, &[]).expect_err("exponential view DAG must fail");
        assert!(
            matches!(err, Error::InvalidQuery { ref message, .. } if message.contains("view expansion limit")),
            "expected view expansion limit error, got {err:?}"
        );

        // Nested subquery inside a window argument must reset `in_window` so inner window calls bind.
        let nested_win =
            parse("SELECT SUM((SELECT ROW_NUMBER() OVER () FROM base LIMIT 1)) OVER () FROM base")
                .expect("parse nested window subquery");
        bind(&nested_win, &cat, &[]).expect("nested subquery window inside outer window must bind");

        // Large IN-list (~10,000 items) within Limit::AstNodes must also bind under MAX_BOUND_NODES.
        let items: String = (0..10_000)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let big_in =
            parse(&format!("SELECT id FROM base WHERE id IN ({items})")).expect("parse big IN");
        bind(&big_in, &cat, &[]).expect("10k-item IN list must bind within MAX_BOUND_NODES");

        struct Cancelled;
        impl rizzdb_core::ctx::Resources for Cancelled {
            fn check_cancel(&self) -> Result<()> {
                Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest))
            }
            fn reserve(&self, _bytes: usize) -> Result<()> {
                Ok(())
            }
            fn release(&self, _bytes: usize) {}
            fn statement_micros(&self) -> i64 {
                0
            }
        }
        let stmt = crate::parser::parse_select_only("SELECT id FROM base").expect("select");
        let mut binder = SqlBinder::new(&cat, BindMode::Strict).with_resources(&Cancelled);
        let err = binder
            .bind_select(&stmt, &mut [])
            .expect_err("cancelled binder must abort");
        assert!(matches!(err, Error::QueryCancelled { .. }), "got {err:?}");
    }
}
