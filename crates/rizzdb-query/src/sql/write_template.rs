//! Plan reuse across unprepared writes that differ only in literals (ADR-0079): the literals an
//! `UPDATE` or `DELETE` compares a column with in its `WHERE` conjunctions, and the literals it
//! assigns to columns, become parameters after the statement's own, and the write is planned
//! once per shape. A shape is kept only when binding gives each such parameter its literal's
//! own type, so that the plan reads the value as the literal would have been read; otherwise
//! the statement is bound with its literals, as before.

use std::sync::{Arc, Mutex};

use rizzdb_core::{CatalogVersion, DataType, Result, Value};
use rizzdb_exec::PreparedWrite;
use rizzdb_sql::Parsed;

use super::pg_catalog;
use crate::reader::ReaderCatalog;

/// Shapes kept per engine instance.
const ENTRIES: usize = 256;

// mem-bounded: O(query params) write-shape cache entry
struct Entry {
    version: CatalogVersion,
    shape: Parsed,
    types: Vec<DataType>,
    /// `None`: the shape binds a parameter to another type than its literal's.
    plan: Option<Arc<PreparedWrite>>,
}

/// Engine-scoped cache of parameterized write shapes (`ADR-0079`, `ADR-0103`).
// mem-bounded: bounded to ENTRIES (256) write shapes
pub(super) struct WriteShapeCache {
    // lock: leaf (held only to find or add a shape; planning runs outside it)
    shapes: Mutex<Vec<Entry>>,
}

impl WriteShapeCache {
    pub(super) fn new() -> Self {
        Self {
            // lock: leaf (held only to find or add a shape; planning runs outside it)
            shapes: Mutex::new(Vec::new()),
        }
    }

    /// The plan of the write `stmt`'s shape and the parameters to run it with (`params`, then its
    /// literals), or `None` when the write has no such literals or its shape does not keep them
    /// as parameters. `hint` gives a parameter value's type hint, `admit` whether a plan may run.
    pub(super) fn plan(
        &self,
        txn: &rizzdb_txn::Txn<'_>,
        stmt: &Parsed,
        params: &[Value],
        version: CatalogVersion,
        hint: impl Fn(&Value) -> Option<DataType>,
        admit: impl Fn(&PreparedWrite) -> bool,
    ) -> Option<Shaped> {
        let (shape, literals) = stmt.with_param_count(params.len()).literals_as_params()?;
        let types: Vec<DataType> = params
            .iter()
            .chain(&literals)
            .map(|v| DataType::of_literal(v).unwrap_or(DataType::Text))
            .collect();
        let found = {
            let shapes = self.shapes.lock().ok()?;
            shapes
                .iter()
                .find(|e| e.version == version && e.types == types && e.shape == shape)
                .map(|e| e.plan.clone())
        };
        let plan = match found {
            Some(plan) => plan,
            None => {
                let hints: Vec<_> = params.iter().chain(&literals).map(&hint).collect();
                let plan = planned(txn, &shape, &hints, &types[params.len()..])
                    .ok()
                    .flatten()
                    .map(Arc::new);
                if let Ok(mut shapes) = self.shapes.lock() {
                    if shapes.len() >= ENTRIES {
                        shapes.remove(0);
                    }
                    shapes.push(Entry {
                        version,
                        shape,
                        types,
                        plan: plan.clone(),
                    });
                }
                plan
            }
        }
        .filter(|p| admit(p))?;
        let mut all = Vec::with_capacity(params.len() + literals.len());
        all.extend_from_slice(params);
        all.extend(literals);
        Some((plan, all))
    }
}

/// A shared plan and the parameters to run it with.
pub(super) type Shaped = (Arc<PreparedWrite>, Vec<Value>);

/// The plan of `shape`, `None` unless binding types its last `literals.len()` parameters as
/// `literals`.
fn planned(
    txn: &rizzdb_txn::Txn<'_>,
    shape: &Parsed,
    hints: &[Option<DataType>],
    literals: &[DataType],
) -> Result<Option<PreparedWrite>> {
    let cat = pg_catalog::CatalogReader::new(txn);
    let mut bound = rizzdb_sql::bind(shape, &ReaderCatalog(&cat), hints)?;
    super::routed::enforce_identity_rules(txn, &mut bound)?;
    let types = match &bound {
        rizzdb_sql::BoundStatement::Update(u) => &u.params,
        rizzdb_sql::BoundStatement::Delete(d) => &d.params,
        _ => return Ok(None),
    };
    if types.len() != hints.len() || !types[hints.len() - literals.len()..].eq(literals) {
        return Ok(None);
    }
    rizzdb_exec::prepare_write(bound, txn)
}
