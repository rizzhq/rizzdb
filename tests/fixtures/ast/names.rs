// Fixture of `cargo xtask check-disallowed` (AST names): outside `rizzdb-sql`, no column name is
// read out of the parsed AST; statements are bound and the bound plan is read (ADR-0076).
// The linter expects exactly the lines that end with a VIOLATION comment to be reported.
// This file is never compiled.

fn bad(e: &SqlExpr, item: &SelectItem, o: &OrderItem, tr: &TableRef) -> Option<String> {
    if let SqlExpr::Column(c) = e { // VIOLATION: reads the reference
        return Some(c.column.clone());
    }
    match item {
        SelectItem::Column { col, .. } => Some(col.column.clone()), // VIOLATION: item name
        SelectItem::QualifiedWildcard(q) => Some(q.clone()), // VIOLATION: qualifier
        SelectItem::Agg { col, .. } => col.as_ref().map(|c| c.column.clone()), // VIOLATION: arg
        SelectItem::Agg { .. } => None,
        SelectItem::Wildcard | SelectItem::Expr { .. } => None,
    };
    match &o.target {
        OrderTarget::Col(c) => Some(c.column.clone()), // VIOLATION: ORDER BY name
        OrderTarget::Agg { func, .. } => None, // VIOLATION: payload read
        OrderTarget::Col(_) | OrderTarget::Agg { .. } => None,
        _ => None,
    };
    let renamed = tr.column_aliases.len(); // VIOLATION: alias list read
    let leaf = matches!(e, SqlExpr::Column(_) | SqlExpr::Literal(_));
    // ast: builds a statement for the binder.
    let built = SqlExpr::Column(ColRef::bare("id"));
    let built = SqlExpr::Column(ColRef::bare("id")); // VIOLATION: built without a marker
    None
}

#[cfg(test)]
mod tests {
    fn test_code_is_exempt(e: &SqlExpr) -> bool {
        matches!(e, SqlExpr::Column(c) if c.column == "id")
    }
}
