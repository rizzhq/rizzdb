//! Logical plan IR (Phase 31): a typed relational tree (`TableScan`, `Filter`, `Project`,
//! `Aggregate`, `Sort`, `Limit`, `Join`, `Empty`) sitting between [`BoundQuery`] and physical
//! planning.

use std::fmt;

use rizzdb_core::{ColumnId, DataType, Error, Result, TableDef, TableId};

use crate::plan::expr_text;
use crate::reader::Reader;
use crate::{AccessPath, BoundAgg, BoundExpr, BoundQuery, Order, Query};

/// An output schema: `(column_name, data_type)` per output position.
pub type Schema = Vec<(String, DataType)>;

/// Join semantics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinKind {
    /// Inner equijoin / theta-join.
    Inner,
    /// Left outer join.
    Left,
    /// Left semi-join (left rows that match at least one right row).
    Semi,
    /// Left anti-join (left rows that match no right row).
    Anti,
}

impl fmt::Display for JoinKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inner => f.write_str("Inner"),
            Self::Left => f.write_str("Left"),
            Self::Semi => f.write_str("Semi"),
            Self::Anti => f.write_str("Anti"),
        }
    }
}

/// A typed logical relational operator tree.
#[derive(Clone, Debug, PartialEq)]
pub enum LogicalPlan {
    /// Scan a base table, with optional projection pruning and pushed-down filter conjuncts.
    TableScan {
        /// The table identifier.
        table: TableId,
        /// The table definition captured at the snapshot.
        def: TableDef,
        /// Pruned column list (`None` means all live columns of `def`).
        projection: Option<Vec<ColumnId>>,
        /// Filter conjuncts pushed down to the scan.
        filters: Vec<BoundExpr>,
        /// Optional forced access path (for tests).
        force: Option<AccessPath>,
    },
    /// Filter rows where `predicate` evaluates to `TRUE`.
    Filter {
        /// Boolean predicate.
        predicate: BoundExpr,
        /// Input relation.
        input: Box<LogicalPlan>,
    },
    /// Project a list of columns from the input relation.
    Project {
        /// Selected table column IDs.
        columns: Vec<ColumnId>,
        /// Output schema.
        schema: Schema,
        /// Input relation.
        input: Box<LogicalPlan>,
    },
    /// Group and aggregate the input relation.
    Aggregate {
        /// Grouping column IDs.
        group_by: Vec<ColumnId>,
        /// Aggregate expressions.
        aggs: Vec<BoundAgg>,
        /// Output schema (group keys followed by aggregates).
        schema: Schema,
        /// Input relation.
        input: Box<LogicalPlan>,
    },
    /// Sort by output positions and directions.
    Sort {
        /// `(output_position, direction)`.
        keys: Vec<(usize, Order)>,
        /// Input relation.
        input: Box<LogicalPlan>,
    },
    /// Keep at most `count` rows.
    Limit {
        /// Maximum number of rows.
        count: usize,
        /// Input relation.
        input: Box<LogicalPlan>,
    },
    /// Join two relations on equality key pairs and an optional residual filter.
    ///
    /// Column indices in `on` are positional indices into `left.schema()` and `right.schema()`.
    Join {
        /// Join kind.
        kind: JoinKind,
        /// Left input relation.
        left: Box<LogicalPlan>,
        /// Right input relation.
        right: Box<LogicalPlan>,
        /// Equality join keys: `(left_pos, right_pos)`.
        on: Vec<(usize, usize)>,
        /// Optional post-join filter over the combined schema (`left` columns `0..L`, `right`
        /// columns `L..L+R`).
        filter: Option<BoundExpr>,
        /// Output schema.
        schema: Schema,
    },
    /// An empty relation producing zero rows with `schema`.
    Empty {
        /// Output schema.
        schema: Schema,
    },
}

impl LogicalPlan {
    /// Output schema `(name, data_type)` of this plan node.
    pub fn schema(&self) -> Schema {
        match self {
            Self::TableScan {
                def, projection, ..
            } => match projection {
                Some(cols) => cols
                    .iter()
                    .map(|c| {
                        let col = &def.columns[c.index()];
                        (col.name.clone(), col.data_type)
                    })
                    .collect(),
                None => def
                    .live_columns()
                    .map(|(_, col)| (col.name.clone(), col.data_type))
                    .collect(),
            },
            Self::Filter { input, .. } | Self::Sort { input, .. } | Self::Limit { input, .. } => {
                input.schema()
            }
            Self::Project { schema, .. }
            | Self::Aggregate { schema, .. }
            | Self::Join { schema, .. }
            | Self::Empty { schema } => schema.clone(),
        }
    }

    /// Lowers a single-table [`BoundQuery`] into a [`LogicalPlan`].
    pub fn from_bound(
        table: TableId,
        def: TableDef,
        bound: &BoundQuery,
        force: Option<AccessPath>,
    ) -> Self {
        let mut node = Self::TableScan {
            table,
            def,
            projection: None,
            filters: Vec::new(),
            force,
        };
        if let Some(predicate) = &bound.filter {
            node = Self::Filter {
                predicate: predicate.clone(),
                input: Box::new(node),
            };
        }
        node = if bound.is_aggregate() {
            Self::Aggregate {
                group_by: bound.group_by.clone(),
                aggs: bound.aggs.clone(),
                schema: bound.output.clone(),
                input: Box::new(node),
            }
        } else {
            Self::Project {
                columns: bound.select.clone(),
                schema: bound.output.clone(),
                input: Box::new(node),
            }
        };
        if !bound.order_by.is_empty() {
            node = Self::Sort {
                keys: bound.order_by.clone(),
                input: Box::new(node),
            };
        }
        if let Some(count) = bound.limit {
            node = Self::Limit {
                count,
                input: Box::new(node),
            };
        }
        node
    }

    /// Constructs a type-checked [`LogicalPlan::Join`] node.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidQuery`] if any key position in `on` is out of bounds or pairs
    /// incompatible types.
    pub fn join(
        kind: JoinKind,
        left: Self,
        right: Self,
        on: Vec<(usize, usize)>,
        filter: Option<BoundExpr>,
    ) -> Result<Self> {
        let left_schema = left.schema();
        let right_schema = right.schema();
        for &(l, r) in &on {
            let Some((_, lt)) = left_schema.get(l) else {
                return Err(Error::InvalidQuery {
                    message: format!("join left key position {l} out of range"),
                });
            };
            let Some((_, rt)) = right_schema.get(r) else {
                return Err(Error::InvalidQuery {
                    message: format!("join right key position {r} out of range"),
                });
            };
            if !DataType::comparable(*lt, *rt) {
                return Err(Error::InvalidQuery {
                    message: format!("join keys of incompatible types {lt:?} and {rt:?}"),
                });
            }
        }
        let mut schema = left_schema;
        if matches!(kind, JoinKind::Inner | JoinKind::Left) {
            schema.extend(right_schema);
        }
        Ok(Self::Join {
            kind,
            left: Box::new(left),
            right: Box::new(right),
            on,
            filter,
            schema,
        })
    }

    /// Finds the base table definition if this subtree has a single base `TableScan`.
    pub(crate) fn base_table_def(&self) -> Option<&TableDef> {
        match self {
            Self::TableScan { def, .. } => Some(def),
            Self::Filter { input, .. }
            | Self::Project { input, .. }
            | Self::Aggregate { input, .. }
            | Self::Sort { input, .. }
            | Self::Limit { input, .. } => input.base_table_def(),
            Self::Join { .. } | Self::Empty { .. } => None,
        }
    }

    fn fmt_node(&self, f: &mut fmt::Formatter<'_>, depth: usize) -> fmt::Result {
        let indent = "  ".repeat(depth);
        match self {
            Self::Limit { count, input } => {
                writeln!(f, "{indent}Limit {count}")?;
                input.fmt_node(f, depth + 1)
            }
            Self::Sort { keys, input } => {
                let schema = input.schema();
                let parts: Vec<String> = keys
                    .iter()
                    .map(|(pos, ord)| {
                        let dir = if *ord == Order::Desc { "desc" } else { "asc" };
                        let name = schema.get(*pos).map_or("?", |(n, _)| n.as_str());
                        format!("{name} {dir}")
                    })
                    .collect();
                writeln!(f, "{indent}Sort [{}]", parts.join(", "))?;
                input.fmt_node(f, depth + 1)
            }
            Self::Aggregate {
                group_by,
                schema,
                input,
                ..
            } => {
                let groups: Vec<&str> = schema[..group_by.len()]
                    .iter()
                    .map(|(n, _)| n.as_str())
                    .collect();
                let aggs: Vec<&str> = schema[group_by.len()..]
                    .iter()
                    .map(|(n, _)| n.as_str())
                    .collect();
                writeln!(
                    f,
                    "{indent}Aggregate group=[{}] aggs=[{}]",
                    groups.join(", "),
                    aggs.join(", ")
                )?;
                input.fmt_node(f, depth + 1)
            }
            Self::Project { schema, input, .. } => {
                let cols: Vec<&str> = schema.iter().map(|(n, _)| n.as_str()).collect();
                writeln!(f, "{indent}Project [{}]", cols.join(", "))?;
                input.fmt_node(f, depth + 1)
            }
            Self::Filter { predicate, input } => {
                let text = match input.base_table_def() {
                    Some(def) => expr_text(def, predicate),
                    None => predicate.to_string(),
                };
                writeln!(f, "{indent}Filter {text}")?;
                input.fmt_node(f, depth + 1)
            }
            Self::Join {
                kind,
                left,
                right,
                on,
                filter,
                ..
            } => {
                let keys: Vec<String> = on.iter().map(|(l, r)| format!("({l}, {r})")).collect();
                match filter {
                    Some(e) => {
                        writeln!(f, "{indent}Join {kind} on=[{}] filter={e}", keys.join(", "))?
                    }
                    None => writeln!(f, "{indent}Join {kind} on=[{}]", keys.join(", "))?,
                }
                left.fmt_node(f, depth + 1)?;
                right.fmt_node(f, depth + 1)
            }
            Self::TableScan {
                def,
                projection,
                filters,
                force,
                ..
            } => {
                write!(f, "{indent}TableScan {}", def.name)?;
                if let Some(cols) = projection {
                    let names: Vec<&str> = cols
                        .iter()
                        .map(|c| def.columns[c.index()].name.as_str())
                        .collect();
                    write!(f, " proj=[{}]", names.join(", "))?;
                }
                if !filters.is_empty() {
                    let preds: Vec<String> = filters.iter().map(|e| expr_text(def, e)).collect();
                    write!(f, " filters=[{}]", preds.join(", "))?;
                }
                if let Some(path) = force {
                    write!(f, " force={path:?}")?;
                }
                writeln!(f)
            }
            Self::Empty { schema } => {
                let cols: Vec<&str> = schema.iter().map(|(n, _)| n.as_str()).collect();
                writeln!(f, "{indent}Empty [{}]", cols.join(", "))
            }
        }
    }
}

impl fmt::Display for LogicalPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.fmt_node(f, 0)
    }
}

/// Binds `query` against `reader` and lowers it to an unoptimized [`LogicalPlan`].
pub fn logical_plan(reader: &impl Reader, query: &Query) -> Result<LogicalPlan> {
    let table = reader.table_id(&query.table)?;
    let def = reader.table_def(table)?;
    let bound = query.bind(&def)?;
    Ok(LogicalPlan::from_bound(table, def, &bound, query.force))
}

/// Binds, lowers, optimizes and formats `query` as a logical plan tree.
pub fn explain_logical(reader: &impl Reader, query: &Query) -> Result<String> {
    let plan = crate::rewrite::optimize(logical_plan(reader, query)?);
    Ok(plan.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{col, count_star, lit, sum};
    use rizzdb_core::schema::ColumnDef;

    fn table(id: u32, name: &str, cols: &[(&str, DataType)]) -> TableDef {
        TableDef {
            id: TableId::new(id),
            name: name.to_owned(),
            columns: cols
                .iter()
                .map(|(n, t)| ColumnDef {
                    name: (*n).to_owned(),
                    data_type: *t,
                    nullable: true,
                })
                .collect(),
            primary_key: vec![ColumnId::ZERO],
            storage: Default::default(),
            evolution: Default::default(),
        }
    }

    #[test]
    fn from_bound_builds_typed_tree() {
        let def = table(
            0,
            "orders",
            &[
                ("id", DataType::Int64),
                ("customer", DataType::Int64),
                ("amount", DataType::Int64),
            ],
        );
        let q = Query::table("orders")
            .filter(col("customer").eq(lit(7)))
            .group_by(["customer"])
            .agg(sum("amount"))
            .agg(count_star())
            .order_by("sum(amount)", Order::Desc)
            .limit(5);
        let bound = q.bind(&def).unwrap();
        let lp = LogicalPlan::from_bound(TableId::ZERO, def, &bound, None);
        assert_eq!(
            lp.schema(),
            vec![
                ("customer".to_owned(), DataType::Int64),
                ("sum(amount)".to_owned(), DataType::Int64),
                ("count(*)".to_owned(), DataType::Int64),
            ]
        );
        let text = lp.to_string();
        assert_eq!(
            text,
            "Limit 5\n  Sort [sum(amount) desc]\n    Aggregate group=[customer] aggs=[sum(amount), count(*)]\n      Filter (customer = 7)\n        TableScan orders\n"
        );
    }

    #[test]
    fn join_validates_keys_and_computes_schema() {
        let orders = table(
            0,
            "orders",
            &[("id", DataType::Int64), ("cust_id", DataType::Int64)],
        );
        let customers = table(
            1,
            "customers",
            &[("id", DataType::Int64), ("name", DataType::Text)],
        );
        let left = LogicalPlan::TableScan {
            table: TableId::new(0),
            def: orders,
            projection: None,
            filters: Vec::new(),
            force: None,
        };
        let right = LogicalPlan::TableScan {
            table: TableId::new(1),
            def: customers,
            projection: None,
            filters: Vec::new(),
            force: None,
        };

        let inner = LogicalPlan::join(
            JoinKind::Inner,
            left.clone(),
            right.clone(),
            vec![(1, 0)],
            None,
        )
        .unwrap();
        assert_eq!(inner.schema().len(), 4);
        assert!(inner.to_string().starts_with("Join Inner on=[(1, 0)]\n"));

        let semi = LogicalPlan::join(
            JoinKind::Semi,
            left.clone(),
            right.clone(),
            vec![(1, 0)],
            None,
        )
        .unwrap();
        assert_eq!(semi.schema().len(), 2);

        // Type mismatch (Int64 vs Text) is rejected.
        let err = LogicalPlan::join(JoinKind::Inner, left, right, vec![(1, 1)], None).unwrap_err();
        assert!(matches!(err, Error::InvalidQuery { .. }));
    }
}
