//! Dynamic `syn`-based semantic oracle coverage gate for `cargo xtask health`.
//!
//! Extracts every variant of `pub enum DataType` directly from `crates/rizzdb-core/src/types/mod.rs`
//! (zero hardcoded type lists) and verifies that Rust and Python generative oracles actually cover
//! every `DataType` variant and required SQL clause — preventing file-existence-only checks from
//! masking 0% coverage of newly added types or SQL features.

use std::collections::BTreeSet;
use std::path::Path;
use syn::visit::Visit;
use syn::{Expr, Item, ItemFn, Pat};

/// Path to the single-source-of-truth `pub enum DataType` definition.
pub(crate) const DATATYPE_MOD_REL: &str = "crates/rizzdb-core/src/types/mod.rs";

/// Semantic coverage checks attached to generative oracle evidence paths.
#[derive(Clone, Copy)]
pub(crate) enum OracleCoverageCheck {
    /// Parses a Rust oracle file with `syn` and verifies `fn_name` contains an exhaustive `match`
    /// covering every variant of `DataType` with zero `_ =>` wildcards and zero empty/skip arms.
    RustExhaustiveDataType {
        file: &'static str,
        fn_name: &'static str,
    },
    /// Verifies non-comment code in a Python SQL oracle covers every `DataType` variant (failing
    /// loudly if a new variant lacks a SQL token mapping) and every required SQL clause token.
    PythonDataTypeAndClauseCoverage {
        file: &'static str,
        required_clauses: &'static [&'static str],
    },
    /// Verifies non-comment Rust source in an oracle harness contains every required SQL clause.
    SqlClauseTokens {
        file: &'static str,
        required_clauses: &'static [&'static str],
    },
}

/// Required SQL clause tokens checked across SQL oracle harnesses.
const SQL_STRUCTURED_CLAUSES: &[&str] = &[
    "LATERAL",
    "DISTINCT ON",
    "WITH TIES",
    "AS ENUM",
    "FROM t2 WHERE",
    "DELETE FROM t2 USING",
    "PREPARE",
    "EXECUTE",
    "SET TIME ZONE",
    "WHERE flag = TRUE",
    "LOWER(tag)",
];

const SQL_ORACLE_HARNESS_CLAUSES: &[&str] = &[
    "LATERAL",
    "DISTINCT ON",
    "WITH TIES",
    "AS ENUM",
    "FROM customers WHERE",
    "DELETE FROM orders USING",
    "PREPARE",
    "EXECUTE",
    "with_time_zone",
    "WHERE status = 'paid'",
    "LOWER(name)",
];

const SPILL_ORACLE_HARNESS_CLAUSES: &[&str] = &["LATERAL", "DISTINCT ON", "WITH TIES", "AS ENUM"];

const SQLANCER_PYTHON_CLAUSES: &[&str] = &[
    "LATERAL",
    "DISTINCT ON",
    "WITH TIES",
    "AS ENUM",
    "FROM sm_sp_ref",
    "DELETE FROM sm_sp USING",
    "PREPARE",
    "EXECUTE",
    "SET TIME ZONE",
    "WHERE active = TRUE",
    "LOWER(tag)",
];

/// Canonical workspace-wide semantic coverage checks run by `cargo xtask health`.
pub(crate) const ORACLE_COVERAGE_CHECKS: &[OracleCoverageCheck] = &[
    OracleCoverageCheck::RustExhaustiveDataType {
        file: "crates/rizzdb-txn/src/testing/fuzz.rs",
        fn_name: "fuzz_core_type_parsers",
    },
    OracleCoverageCheck::RustExhaustiveDataType {
        file: "crates/rizzdb/src/testing.rs",
        fn_name: "sql_structured_type_fixture",
    },
    OracleCoverageCheck::SqlClauseTokens {
        file: "crates/rizzdb/src/testing.rs",
        required_clauses: SQL_STRUCTURED_CLAUSES,
    },
    OracleCoverageCheck::RustExhaustiveDataType {
        file: "crates/rizzdb-query/tests/sql_oracle_harness/mod.rs",
        fn_name: "sql_oracle_type_fixture",
    },
    OracleCoverageCheck::SqlClauseTokens {
        file: "crates/rizzdb-query/tests/sql_oracle_harness/mod.rs",
        required_clauses: SQL_ORACLE_HARNESS_CLAUSES,
    },
    OracleCoverageCheck::RustExhaustiveDataType {
        file: "crates/rizzdb-query/tests/spill_oracle_harness/mod.rs",
        fn_name: "spill_oracle_type_fixture",
    },
    OracleCoverageCheck::SqlClauseTokens {
        file: "crates/rizzdb-query/tests/spill_oracle_harness/mod.rs",
        required_clauses: SPILL_ORACLE_HARNESS_CLAUSES,
    },
    OracleCoverageCheck::PythonDataTypeAndClauseCoverage {
        file: "scripts/sqlancer_oracles.py",
        required_clauses: SQLANCER_PYTHON_CLAUSES,
    },
];

/// Dynamically extracts every variant name of `pub enum DataType` from `src` via `syn`.
pub(crate) fn extract_datatype_variants(src: &str) -> Result<Vec<String>, String> {
    let parsed = syn::parse_file(src).map_err(|e| format!("failed to parse DataType mod: {e}"))?;
    for item in parsed.items {
        if let Item::Enum(e) = item
            && e.ident == "DataType"
        {
            let variants: Vec<String> = e.variants.iter().map(|v| v.ident.to_string()).collect();
            if variants.is_empty() {
                return Err("enum DataType has zero variants".to_owned());
            }
            return Ok(variants);
        }
    }
    Err("could not find `enum DataType` definition".to_owned())
}

/// Maps a `DataType` variant name to the SQL type tokens expected in `scripts/sqlancer_oracles.py`.
///
/// Any newly added `DataType` variant without an explicit entry here immediately fails CI.
fn sql_tokens_for_datatype(variant: &str) -> Result<&'static [&'static str], String> {
    match variant {
        "Int16" => Ok(&["SMALLINT", "INT2"]),
        "Int32" => Ok(&["INTEGER", "INT4"]),
        "Int64" => Ok(&["BIGINT", "INT8"]),
        "Float32" => Ok(&["REAL", "FLOAT4"]),
        "Float64" => Ok(&["DOUBLE PRECISION", "FLOAT8"]),
        "Bool" => Ok(&["BOOLEAN", "BOOL"]),
        "Text" => Ok(&["TEXT"]),
        "Json" => Ok(&["JSON", "JSONB"]),
        "Decimal" => Ok(&["NUMERIC", "DECIMAL"]),
        "Date" => Ok(&["DATE"]),
        "Timestamp" => Ok(&["TIMESTAMP"]),
        "Bytes" => Ok(&["BYTEA"]),
        "Uuid" => Ok(&["UUID"]),
        "Timestamptz" => Ok(&["TIMESTAMPTZ", "TIMESTAMP WITH TIME ZONE"]),
        "Interval" => Ok(&["INTERVAL"]),
        "Time" => Ok(&["TIME"]),
        "Enum" => Ok(&["AS ENUM", "USER-DEFINED"]),
        "Array" => Ok(&["INT[]", "ARRAY["]),
        other => Err(format!(
            "oracle_cov: DataType::{other} has no SQL oracle token mapping in tools/xtask/src/health/oracle_cov.rs"
        )),
    }
}

/// Verifies every registered semantic oracle coverage check against `root`.
pub(crate) fn verify_oracle_coverage(root: &Path) -> Result<usize, String> {
    let dt_path = root.join(DATATYPE_MOD_REL);
    let dt_src = std::fs::read_to_string(&dt_path)
        .map_err(|e| format!("failed to read {}: {e}", dt_path.display()))?;
    let variants = extract_datatype_variants(&dt_src)?;

    for check in ORACLE_COVERAGE_CHECKS {
        match *check {
            OracleCoverageCheck::RustExhaustiveDataType { file, fn_name } => {
                let src = read_rel(root, file)?;
                check_rust_exhaustive_datatype(file, fn_name, &src, &variants)?;
            }
            OracleCoverageCheck::PythonDataTypeAndClauseCoverage {
                file,
                required_clauses,
            } => {
                let src = read_rel(root, file)?;
                check_python_datatype_and_clauses(file, &src, &variants, required_clauses)?;
            }
            OracleCoverageCheck::SqlClauseTokens {
                file,
                required_clauses,
            } => {
                let src = read_rel(root, file)?;
                check_rust_sql_clauses(file, &src, required_clauses)?;
            }
        }
    }
    Ok(variants.len())
}

fn read_rel(root: &Path, rel: &str) -> Result<String, String> {
    let p = root.join(rel);
    std::fs::read_to_string(&p).map_err(|e| format!("failed to read {}: {e}", p.display()))
}

/// Verifies `fn_name` in `src` contains a `match` covering every `DataType` variant with zero
/// wildcard (`_ =>`) arms and zero empty/skip (`continue`, `{}`, `()`, `todo!()`, `unimplemented!()`) arms.
pub(crate) fn check_rust_exhaustive_datatype(
    file: &str,
    fn_name: &str,
    src: &str,
    expected_variants: &[String],
) -> Result<(), String> {
    let parsed = syn::parse_file(src).map_err(|e| format!("{file}: syn parse failed: {e}"))?;
    let target_fn = find_fn(&parsed.items, fn_name)
        .ok_or_else(|| format!("{file}: missing oracle DataType witness function `{fn_name}`"))?;

    let mut finder = MatchFinder {
        matches: Vec::new(),
    };
    finder.visit_item_fn(target_fn);
    if finder.matches.is_empty() {
        return Err(format!(
            "{file}:{fn_name}: expected exhaustive `match` over `DataType` variants"
        ));
    }

    let expected_set: BTreeSet<&str> = expected_variants.iter().map(String::as_str).collect();
    let mut best_missing: Option<Vec<String>> = None;

    for m in finder.matches {
        let mut matched: BTreeSet<String> = BTreeSet::new();
        let mut has_wild = false;
        let mut skipped_arms: Vec<String> = Vec::new();
        let mut looks_like_datatype_match = false;

        for arm in &m.arms {
            let mut arm_variants = Vec::new();
            let mut arm_wild = false;
            collect_pat_variants(&arm.pat, &mut arm_variants, &mut arm_wild);
            if arm_wild {
                has_wild = true;
            }
            for v in &arm_variants {
                if expected_set.contains(v.as_str()) {
                    looks_like_datatype_match = true;
                }
            }
            if is_skip_or_empty_expr(&arm.body) {
                let label = if arm_variants.is_empty() {
                    "_".to_owned()
                } else {
                    arm_variants.join(" | ")
                };
                skipped_arms.push(label);
            }
            for v in arm_variants {
                matched.insert(v);
            }
        }

        if !looks_like_datatype_match {
            continue;
        }
        if has_wild {
            return Err(format!(
                "{file}:{fn_name}: DataType witness `match` must not contain wildcard `_` arm"
            ));
        }
        if !skipped_arms.is_empty() {
            return Err(format!(
                "{file}:{fn_name}: DataType witness `match` contains empty/skip arm(s): {}",
                skipped_arms.join(", ")
            ));
        }
        let missing: Vec<String> = expected_variants
            .iter()
            .filter(|v| !matched.contains(v.as_str()))
            .cloned()
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        best_missing = Some(missing);
    }

    match best_missing {
        Some(missing) => Err(format!(
            "{file}:{fn_name}: DataType witness `match` missing variant(s): {}",
            missing.join(", ")
        )),
        None => Err(format!(
            "{file}:{fn_name}: no `match` over `DataType` variants found"
        )),
    }
}

fn find_fn<'a>(items: &'a [Item], fn_name: &str) -> Option<&'a ItemFn> {
    for item in items {
        match item {
            Item::Fn(f) if f.sig.ident == fn_name => return Some(f),
            Item::Mod(m) => {
                if let Some((_, sub)) = &m.content
                    && let Some(f) = find_fn(sub, fn_name)
                {
                    return Some(f);
                }
            }
            _ => {}
        }
    }
    None
}

struct MatchFinder<'a> {
    matches: Vec<&'a syn::ExprMatch>,
}

impl<'a> Visit<'a> for MatchFinder<'a> {
    fn visit_expr_match(&mut self, node: &'a syn::ExprMatch) {
        self.matches.push(node);
        syn::visit::visit_expr_match(self, node);
    }
}

fn collect_pat_variants(pat: &Pat, out: &mut Vec<String>, has_wild: &mut bool) {
    match pat {
        Pat::Wild(_) => *has_wild = true,
        Pat::Or(or_pat) => {
            for case in &or_pat.cases {
                collect_pat_variants(case, out, has_wild);
            }
        }
        Pat::Path(p) => {
            if let Some(seg) = p.path.segments.last() {
                out.push(seg.ident.to_string());
            }
        }
        Pat::TupleStruct(ts) => {
            if let Some(seg) = ts.path.segments.last() {
                out.push(seg.ident.to_string());
            }
        }
        Pat::Struct(st) => {
            if let Some(seg) = st.path.segments.last() {
                out.push(seg.ident.to_string());
            }
        }
        Pat::Ident(id) => {
            if id.subpat.is_none() {
                out.push(id.ident.to_string());
            } else if let Some((_, sub)) = &id.subpat {
                collect_pat_variants(sub, out, has_wild);
            }
        }
        Pat::Reference(r) => collect_pat_variants(&r.pat, out, has_wild),
        Pat::Paren(p) => collect_pat_variants(&p.pat, out, has_wild),
        _ => {}
    }
}

fn is_skip_or_empty_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Continue(_) => true,
        Expr::Tuple(t) => t.elems.is_empty(),
        Expr::Block(b) => {
            b.block.stmts.is_empty()
                || (b.block.stmts.len() == 1
                    && match &b.block.stmts[0] {
                        syn::Stmt::Expr(e, _) => is_skip_or_empty_expr(e),
                        _ => false,
                    })
        }
        Expr::Macro(m) => {
            let Some(last) = m.mac.path.segments.last() else {
                return false;
            };
            matches!(last.ident.to_string().as_str(), "todo" | "unimplemented")
        }
        _ => false,
    }
}

/// Verifies non-comment Python source covers every extracted `DataType` variant and required clause.
pub(crate) fn check_python_datatype_and_clauses(
    file: &str,
    src: &str,
    expected_variants: &[String],
    required_clauses: &[&str],
) -> Result<(), String> {
    let code = strip_python_comments(src).to_ascii_uppercase();
    for variant in expected_variants {
        let tokens = sql_tokens_for_datatype(variant)?;
        if !tokens
            .iter()
            .any(|tok| code.contains(&tok.to_ascii_uppercase()))
        {
            return Err(format!(
                "{file}: missing Python SQL oracle coverage for DataType::{variant} (expected one of {tokens:?} in non-comment code)"
            ));
        }
    }
    for &clause in required_clauses {
        if !code.contains(&clause.to_ascii_uppercase()) {
            return Err(format!(
                "{file}: missing required SQL clause `{clause}` in non-comment Python oracle code"
            ));
        }
    }
    Ok(())
}

/// Verifies non-comment Rust source covers every required SQL clause token.
pub(crate) fn check_rust_sql_clauses(
    file: &str,
    src: &str,
    required_clauses: &[&str],
) -> Result<(), String> {
    let code = strip_rust_comments(src).to_ascii_uppercase();
    for &clause in required_clauses {
        if !code.contains(&clause.to_ascii_uppercase()) {
            return Err(format!(
                "{file}: missing required SQL clause `{clause}` in non-comment oracle code"
            ));
        }
    }
    Ok(())
}

/// Strips Python `# ...` comments outside single/double/triple-quoted string literals.
fn strip_python_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    let mut quote: Option<(u8, bool)> = None; // (quote_byte, is_triple)

    while i < bytes.len() {
        let b = bytes[i];
        if let Some((q, triple)) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                out.push(bytes[i] as char);
                out.push(bytes[i + 1] as char);
                i += 2;
                continue;
            }
            if triple {
                if i + 2 < bytes.len() && bytes[i] == q && bytes[i + 1] == q && bytes[i + 2] == q {
                    out.push(q as char);
                    out.push(q as char);
                    out.push(q as char);
                    i += 3;
                    quote = None;
                    continue;
                }
            } else if b == q {
                out.push(b as char);
                i += 1;
                quote = None;
                continue;
            }
            out.push(b as char);
            i += 1;
            continue;
        }

        if b == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'\'' || b == b'"' {
            if i + 2 < bytes.len() && bytes[i + 1] == b && bytes[i + 2] == b {
                out.push(b as char);
                out.push(b as char);
                out.push(b as char);
                i += 3;
                quote = Some((b, true));
            } else {
                out.push(b as char);
                i += 1;
                quote = Some((b, false));
            }
            continue;
        }
        out.push(b as char);
        i += 1;
    }
    out
}

/// Strips Rust `//` line comments and nested `/* ... */` block comments while preserving string
/// literals (where generated SQL templates live).
fn strip_rust_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    let mut in_string = false;
    let mut block_depth = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if block_depth > 0 {
            if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                block_depth += 1;
                i += 2;
            } else if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                block_depth -= 1;
                i += 2;
            } else {
                if b == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            continue;
        }
        if in_string {
            if b == b'\\' && i + 1 < bytes.len() {
                out.push(bytes[i] as char);
                out.push(bytes[i + 1] as char);
                i += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            out.push(b as char);
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            block_depth = 1;
            i += 2;
            continue;
        }
        if b == b'"' {
            in_string = true;
        }
        out.push(b as char);
        i += 1;
    }
    out
}
