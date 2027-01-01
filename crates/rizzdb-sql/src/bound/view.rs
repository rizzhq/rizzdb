//! View definition binding and canonical wildcard/sequence-literal expansion (`docs/internals/mvcc-and-transactions.md`).

#[cfg(not(feature = "std"))]
use crate::alloc_prelude::{String, ToOwned, Vec};

use rizzdb_core::Result;

use super::finalize::{check_final_types, finalize_select};
use crate::CatalogLookup;
use crate::ir::{BindMode, BoundSelect};

/// Binds a view's `SELECT` SQL against `catalog`, expanding `*` and `qual.*` wildcards into
/// explicit qualified column references, qualifying unqualified sequence literals in
/// `nextval`/`currval`/`setval` calls, and extracting direct ID-based [`rizzdb_core::ViewDep`]
/// entries (`docs/internals/mvcc-and-transactions.md`).
pub fn bind_view_definition(
    sql: &str,
    catalog: &impl CatalogLookup,
) -> Result<(BoundSelect, String, Vec<rizzdb_core::ViewDep>)> {
    let stmt = crate::parser::parse_select_only(sql)?;
    let mut binder = crate::SqlBinder::new(catalog, BindMode::Strict);
    binder.enable_view_capture();
    let mut bound = binder.bind_select(&stmt, &mut [])?;
    finalize_select(&mut bound);
    check_final_types(&bound)?;
    let (deps, raw_expansions) = binder.take_view_capture();
    // Deduplicate identical spans (e.g., recursive CTE re-binding after widening), keeping last.
    let mut expansions: Vec<(usize, usize, String)> = Vec::new();
    for (start, end, text) in raw_expansions {
        if let Some(existing) = expansions
            .iter_mut()
            .find(|(s, e, _)| *s == start && *e == end)
        {
            existing.2 = text;
        } else {
            expansions.push((start, end, text));
        }
    }
    // Splice right-to-left so earlier byte offsets stay valid.
    expansions.sort_by_key(|a| core::cmp::Reverse(a.0));
    let mut expanded_sql = sql.to_owned();
    let mut last_start = usize::MAX;
    for (start, end, replacement) in expansions {
        if start <= end && end <= expanded_sql.len() && end <= last_start {
            expanded_sql.replace_range(start..end, &replacement);
            last_start = start;
        }
    }
    Ok((bound, expanded_sql, deps))
}
