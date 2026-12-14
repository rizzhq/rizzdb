// Fixture of `cargo xtask check-disallowed` (scope rules): a join's scoping rules (NATURAL
// common columns, their shadowing, SEMI/ANTI visibility, `*`) live in `BindScope`
// (ADR-0068); elsewhere a join's `.natural` flag is only passed to `push_join` or copied.
// The linter expects exactly the lines that end with a VIOLATION comment to be reported.
// This file is never compiled.

fn bad(scope: &mut BindScope, j: &JoinClause, cols: &[(String, DataType)]) -> Result<()> {
    if j.natural { // VIOLATION: a NATURAL rule of its own
        hide_common(cols);
    }
    let shadowed = scope.entries[0].natural_shadow; // VIOLATION: shadow flag read
    let k = JoinClause {
        natural: j.natural,
        ..j.clone()
    };
    let joined = scope.push_join(Some(j.table.qualifier()), cols, j.natural)?;
    let joined = scope.push_join(
        Some(j.table.qualifier()),
        cols,
        j.natural,
    )?;
    let natural = rules::natural(j); // a call named natural is not the flag
    // scope: a decorrelation bail-out, not a scoping rule.
    if j.natural {
        return Ok(());
    }
    let _ = keep(j.natural); // VIOLATION: passed elsewhere
    Ok(())
}

#[cfg(test)]
mod tests {
    fn test_code_is_exempt(j: &JoinClause) -> bool {
        j.natural
    }
}
