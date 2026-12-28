//! `cargo xtask health`: deterministic subsystem structural health & oracle telemetry.
//!
//! Partitions every tracked production Rust file across the core crates (excluding
//! `experimental/`, `rizzdb-bench`, and `rizzdb-demo-shop`) into disjoint subsystems.
//! Uses a full Rust AST parser (`syn`) for exact item-level `#[cfg(test|loom|shuttle)]`
//! exclusion, function length & SonarSource cognitive complexity, panic/unsafe hygiene,
//! and struct-field/call-site `VfsReadFile` tracking, paired with `proc-macro2` 60-token
//! normalized shingling for DRY clone detection.
//!
//! See `docs/project/health.md` for the continuous Project Health rubric paired with this telemetry.

use crate::count::{SUPPORT_FILES, test_files, working_tree_rust_files};
use crate::tokens::{Kind, Tok, lex};
use serde_json::{Value as JsonValue, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;
use syn::visit::{self, Visit};

const CORE_CRATES: &[&str] = &[
    "rizzdb-wire",
    "rizzdb-sync",
    "rizzdb-log",
    "rizzdb-lsm",
    "rizzdb-store",
    "rizzdb-index",
    "rizzdb-core",
    "rizzdb-txn",
    "rizzdb-sql",
    "rizzdb-exec",
    "rizzdb-query",
    "rizzdb-server",
    "rizzdb",
];

const SEG_ORCH_FILES: &[&str] = &[
    "crates/rizzdb-txn/src/seg_store/mod.rs",
    "crates/rizzdb-txn/src/seg_store/lifecycle.rs",
    "crates/rizzdb-txn/src/seg_store/build.rs",
    "crates/rizzdb-txn/src/seg_store/query.rs",
    "crates/rizzdb-txn/src/seg_store/recovery.rs",
    "crates/rizzdb-txn/src/bitmap_segments.rs",
    "crates/rizzdb-txn/src/json_bitmap.rs",
    "crates/rizzdb-txn/src/fts.rs",
    "crates/rizzdb-txn/src/index.rs",
    "crates/rizzdb-txn/src/index/read.rs",
    "crates/rizzdb-txn/src/facets.rs",
    "crates/rizzdb-txn/src/recovery.rs",
    "crates/rizzdb-txn/src/verify/mod.rs",
    "crates/rizzdb-txn/src/verify/cross.rs",
    "crates/rizzdb-txn/src/verify/offline.rs",
];

const EXEC_SUBQ_PREFIXES: &[&str] = &[
    "crates/rizzdb-exec/src/subquery/",
    "crates/rizzdb-exec/src/window/",
];

const EXEC_SUBQ_FILES: &[&str] = &[
    "crates/rizzdb-exec/src/set_op.rs",
    "crates/rizzdb-exec/src/decorrelate.rs",
];

const WIRE_COPY_PREFIXES: &[&str] = &[
    "crates/rizzdb-server/src/wire/",
    "crates/rizzdb-server/src/copy/",
];

const WIRE_COPY_FILES: &[&str] = &["crates/rizzdb-server/src/scram.rs"];

const ORACLE_KEYS: [&str; 7] = [
    "sim_crash",
    "enospc",
    "loom_shuttle",
    "prop_meta",
    "diff",
    "fuzz",
    "spill_ltm",
];

const ORACLE_HEADERS: [&str; 7] = ["Sim", "ENOSPC", "Loom/Sh", "Prop", "Diff", "Fuzz", "Spill"];

const RUST_KEYWORDS: &[&str] = &[
    "Self", "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
    "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move",
    "mut", "pub", "ref", "return", "self", "static", "struct", "super", "trait", "true", "type",
    "unsafe", "use", "where", "while",
];

const SHINGLE_LEN: usize = 60;
const BIG_FILE_THRESHOLD: usize = 1500;
const LONG_FN_THRESHOLD: usize = 100;
const HIGH_COG_THRESHOLD: usize = 25;

#[derive(Clone, Copy)]
enum OracleSpec {
    /// Not applicable to this subsystem (`-`).
    Na,
    /// Applicable to this subsystem, currently missing automated coverage (`.`).
    #[allow(dead_code)] // kept for future subsystems; currently 0 oracle gaps workspace-wide
    Gap,
    /// Verified present when every listed repository-relative path exists (`Y`).
    Evidence(&'static [&'static str]),
}

struct SubsystemDef {
    slug: &'static str,
    title: &'static str,
    /// Ordered to match [`ORACLE_KEYS`].
    oracles: [OracleSpec; 7],
}

const SUBSYSTEMS: &[SubsystemDef] = &[
    SubsystemDef {
        slug: "sync",
        title: "Sync & Concurrency",
        oracles: [
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Evidence(&["crates/rizzdb-txn/src/pipeline_loom.rs"]),
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Na,
        ],
    },
    SubsystemDef {
        slug: "log",
        title: "Log, WAL, Manifest & VFS",
        oracles: [
            OracleSpec::Evidence(&["crates/rizzdb-log/tests/sim_pages.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/fast/hostile_env.rs"]),
            OracleSpec::Na,
            OracleSpec::Evidence(&["crates/rizzdb-log/tests/suite"]),
            OracleSpec::Na,
            OracleSpec::Evidence(&[
                "fuzz/fuzz_targets/wal_decoder.rs",
                "fuzz/fuzz_targets/manifest_decoder.rs",
                "fuzz/fuzz_targets/blob_decoder.rs",
            ]),
            OracleSpec::Na,
        ],
    },
    SubsystemDef {
        slug: "storage",
        title: "LSM & Columnar Storage",
        oracles: [
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/slow/persisted_crash.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/fast/hostile_env.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/src/lsm_publish_loom.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-lsm/tests/fast"]),
            OracleSpec::Evidence(&["crates/rizzdb-lsm/tests/diff"]),
            OracleSpec::Evidence(&["fuzz/fuzz_targets/lsm_run.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-bench/tests/resource"]),
        ],
    },
    SubsystemDef {
        slug: "index-fmt",
        title: "Index Formats & Evaluators",
        oracles: [
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/fast/index_oracle.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/diff"]),
            OracleSpec::Evidence(&[
                "fuzz/fuzz_targets/idx_decoder.rs",
                "fuzz/fuzz_targets/jbm_decoder.rs",
                "fuzz/fuzz_targets/fts_decoder.rs",
            ]),
            OracleSpec::Na,
        ],
    },
    SubsystemDef {
        slug: "core",
        title: "Core Types, Values & Memory",
        oracles: [
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Evidence(&[
                "crates/rizzdb-core/src/memory/mod.rs",
                "crates/rizzdb-core/src/memory/alloc.rs",
            ]),
            OracleSpec::Evidence(&["crates/rizzdb-core/src/types/tests.rs"]),
            OracleSpec::Evidence(&["scripts/verify-pg-compat.py"]),
            OracleSpec::Evidence(&["fuzz/fuzz_targets/core_parsers.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/chunked_memory_bound.rs"]),
        ],
    },
    SubsystemDef {
        slug: "txn-core",
        title: "Txn, MVCC, Locks & Pipeline",
        oracles: [
            OracleSpec::Evidence(&["crates/rizzdb-txn/src/sim_history_tests.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/fast/hostile_env.rs"]),
            OracleSpec::Evidence(&[
                "crates/rizzdb-txn/src/pipeline_loom.rs",
                "crates/rizzdb-txn/src/lock_table_loom.rs",
                "crates/rizzdb-txn/src/shuttle_tests.rs",
            ]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/metamorphic_harness"]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/diff"]),
            OracleSpec::Evidence(&["fuzz/fuzz_targets/spill_decoder.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/chunked_memory_bound.rs"]),
        ],
    },
    SubsystemDef {
        slug: "seg-orch",
        title: "Derived .seg Orch & Recovery",
        oracles: [
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/fast/persisted_recovery.rs"]),
            OracleSpec::Evidence(&[
                "crates/rizzdb-txn/tests/fast/seg_enospc.rs",
                "crates/rizzdb-txn/tests/fast/fts_segments.rs",
            ]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/src/seg_store/shuttle_tests.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/fast/verify_scrub.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/fast/index_oracle.rs"]),
            OracleSpec::Evidence(&[
                "fuzz/fuzz_targets/jbm_decoder.rs",
                "fuzz/fuzz_targets/fts_decoder.rs",
            ]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/fast/open_run_files.rs"]),
        ],
    },
    SubsystemDef {
        slug: "sql",
        title: "SQL Frontend, Parser & Binder",
        oracles: [
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Evidence(&["scripts/sqlancer_oracles.py"]),
            OracleSpec::Evidence(&["scripts/verify-pg-compat.py"]),
            OracleSpec::Evidence(&[
                "fuzz/fuzz_targets/sql_frontend.rs",
                "fuzz/fuzz_targets/sql_structured.rs",
            ]),
            OracleSpec::Na,
        ],
    },
    SubsystemDef {
        slug: "exec-core",
        title: "Exec Core (Scan/Join/Agg/Vec)",
        oracles: [
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Evidence(&["scripts/sqlancer_oracles.py"]),
            OracleSpec::Evidence(&["crates/rizzdb-query/tests/sql_oracle_harness"]),
            OracleSpec::Evidence(&["fuzz/fuzz_targets/sql_structured.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-query/tests/spill_oracle_harness"]),
        ],
    },
    SubsystemDef {
        slug: "exec-subq",
        title: "Exec Subqueries, CTE & Window",
        oracles: [
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Evidence(&["scripts/sqlancer_oracles.py"]),
            OracleSpec::Evidence(&["scripts/verify-pg-compat.py"]),
            OracleSpec::Evidence(&["fuzz/fuzz_targets/sql_structured.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-query/tests/spill_oracle_harness"]),
        ],
    },
    SubsystemDef {
        slug: "query",
        title: "Query, Session, DDL & Catalog",
        oracles: [
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Evidence(&["crates/rizzdb-query/tests/fast"]),
            OracleSpec::Evidence(&["scripts/verify-pg-compat.py"]),
            OracleSpec::Evidence(&["fuzz/fuzz_targets/sql_structured.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-query/tests/spill_oracle_harness"]),
        ],
    },
    SubsystemDef {
        slug: "wire-copy",
        title: "pgwire Framing, SCRAM & COPY",
        oracles: [
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Evidence(&["crates/rizzdb-server/tests/suite"]),
            OracleSpec::Evidence(&["scripts/verify-pg-compat.py"]),
            OracleSpec::Evidence(&["fuzz/fuzz_targets/pgwire_protocol.rs"]),
            OracleSpec::Na,
        ],
    },
    SubsystemDef {
        slug: "server-ops",
        title: "Server Runtime, Proto & Facade",
        oracles: [
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Na,
            OracleSpec::Evidence(&["crates/rizzdb-server/tests/suite"]),
            OracleSpec::Evidence(&["scripts/verify-pg-compat.py"]),
            OracleSpec::Evidence(&["fuzz/fuzz_targets/pgwire_protocol.rs"]),
            OracleSpec::Evidence(&[
                "crates/rizzdb-server/tests/suite/runtime_ops.rs",
                "crates/rizzdb/tests/suite",
            ]),
        ],
    },
];

pub(crate) enum HealthMode {
    Markdown { since: Option<String> },
    Json { since: Option<String> },
    Subsystem(String),
    Check,
    CheckCoverage,
    UpdateBaseline,
}

fn is_support_file(rel: &str) -> bool {
    SUPPORT_FILES.iter().any(|&sup| {
        if rel == sup {
            return true;
        }
        let stem = sup
            .strip_suffix("/mod.rs")
            .or_else(|| sup.strip_suffix(".rs"))
            .unwrap_or(sup);
        rel.strip_prefix(stem)
            .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn classify_subsystem(rel: &str) -> Option<&'static str> {
    let mut parts = rel.split('/');
    if parts.next()? != "crates" {
        return None;
    }
    let krate = parts.next()?;
    if parts.next()? != "src" || !CORE_CRATES.contains(&krate) {
        return None;
    }
    let slug = match krate {
        "rizzdb-sync" => "sync",
        "rizzdb-log" => "log",
        "rizzdb-wire" | "rizzdb-lsm" | "rizzdb-store" => "storage",
        "rizzdb-index" => "index-fmt",
        "rizzdb-core" => "core",
        "rizzdb-txn" => {
            if SEG_ORCH_FILES.contains(&rel) {
                "seg-orch"
            } else {
                "txn-core"
            }
        }
        "rizzdb-sql" => "sql",
        "rizzdb-exec" => {
            if EXEC_SUBQ_FILES.contains(&rel)
                || EXEC_SUBQ_PREFIXES.iter().any(|p| rel.starts_with(p))
            {
                "exec-subq"
            } else {
                "exec-core"
            }
        }
        "rizzdb-query" => "query",
        "rizzdb-server" => {
            if WIRE_COPY_FILES.contains(&rel)
                || WIRE_COPY_PREFIXES.iter().any(|p| rel.starts_with(p))
            {
                "wire-copy"
            } else {
                "server-ops"
            }
        }
        "rizzdb" => "server-ops",
        _ => return None,
    };
    Some(slug)
}

fn evaluate_oracles(root: &Path, sub: &SubsystemDef) -> Result<[&'static str; 7], String> {
    let mut out = [""; 7];
    for (idx, spec) in sub.oracles.iter().enumerate() {
        out[idx] = match spec {
            OracleSpec::Na => "-",
            OracleSpec::Gap => ".",
            OracleSpec::Evidence(paths) => {
                for &p in *paths {
                    if !root.join(p).exists() {
                        return Err(format!(
                            "stale oracle path for subsystem '{}' ({}): {p}",
                            sub.slug, ORACLE_KEYS[idx]
                        ));
                    }
                }
                "Y"
            }
        };
    }
    Ok(out)
}

fn collect_prod_files(root: &Path) -> Result<Vec<(String, &'static str)>, String> {
    let tracked = working_tree_rust_files(root)?;
    let test_set: HashSet<&str> = test_files(&tracked).into_iter().collect();
    let mut out = Vec::new();
    let mut unassigned = Vec::new();
    for rel in &tracked {
        let mut parts = rel.split('/');
        if parts.next() != Some("crates") {
            continue;
        }
        let Some(krate) = parts.next() else {
            continue;
        };
        if !CORE_CRATES.contains(&krate) || parts.next() != Some("src") {
            continue;
        }
        if is_support_file(rel) || test_set.contains(rel.as_str()) {
            continue;
        }
        if let Some(slug) = classify_subsystem(rel) {
            out.push((rel.clone(), slug));
        } else {
            unassigned.push(rel.clone());
        }
    }
    if !unassigned.is_empty() {
        return Err(format!(
            "unassigned core production files: {}",
            unassigned.join(", ")
        ));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Full Rust AST (`syn`) analysis: test-cfg filtering, cognitive complexity,
// function LOC, panic/unsafe/disallowed hygiene, and VFS handle fields/opens.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct FnMetrics {
    name: String,
    start_line: usize,
    loc: usize,
    cog_complexity: usize,
    max_ctrl_depth: usize,
}

#[derive(Debug)]
struct FileMetrics {
    rel: String,
    subsystem: &'static str,
    prod_loc: usize,
    fns: Vec<FnMetrics>,
    max_ctrl_depth: usize,
    panics: usize,
    unsafe_cnt: usize,
    disallowed_allows: usize,
    direct_vfs_handles: usize,
    mem_bounded: usize,
    norm_tokens: Vec<String>,
}

fn is_code_line(line: &str) -> bool {
    let trimmed = line.trim_start_matches([' ', '\t']);
    !trimmed.is_empty() && !trimmed.starts_with("//")
}

/// Evaluates whether a `#[cfg(...)]` predicate gates an item solely under `test`, `loom`,
/// `shuttle`, or `kani`.
fn cfg_meta_is_test_only(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::Path(path) => path.get_ident().is_some_and(|id| {
            matches!(
                id.to_string().as_str(),
                "test" | "loom" | "shuttle" | "kani"
            )
        }),
        syn::Meta::NameValue(_) => false,
        syn::Meta::List(list) => {
            if list.path.is_ident("not") {
                return false;
            }
            let Ok(args) = list.parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            ) else {
                return false;
            };
            if list.path.is_ident("all") {
                args.iter().any(cfg_meta_is_test_only)
            } else if list.path.is_ident("any") {
                !args.is_empty() && args.iter().all(cfg_meta_is_test_only)
            } else {
                false
            }
        }
    }
}

/// Returns `true` if any attribute on an item gates it solely under `test`, `loom`, or `shuttle`.
fn has_test_cfg_attr(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("cfg") {
            return false;
        }
        let Ok(nested) = attr.parse_args_with(
            syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
        ) else {
            return false;
        };
        nested.iter().any(cfg_meta_is_test_only)
    })
}

fn count_disallowed_allows(attrs: &[syn::Attribute]) -> usize {
    let mut count = 0usize;
    for attr in attrs {
        if !attr.path().is_ident("allow") {
            continue;
        }
        let mut hit = false;
        let _ = attr.parse_nested_meta(|meta| {
            if meta
                .path
                .segments
                .iter()
                .any(|seg| seg.ident.to_string().starts_with("disallowed_"))
            {
                hit = true;
            }
            if meta.input.peek(syn::token::Paren) {
                let _ = meta.parse_nested_meta(|_| Ok(()));
            }
            Ok(())
        });
        if hit {
            count += 1;
        }
    }
    count
}

fn attrs_start_line(attrs: &[syn::Attribute], fallback: usize) -> usize {
    attrs
        .first()
        .map_or(fallback, |a| a.pound_token.span.start().line)
}

fn type_mentions_ident(ty: &syn::Type, needle: &str) -> bool {
    struct TypeIdentFinder<'a> {
        needle: &'a str,
        found: bool,
    }
    impl<'ast> Visit<'ast> for TypeIdentFinder<'_> {
        fn visit_path_segment(&mut self, seg: &'ast syn::PathSegment) {
            if seg.ident == self.needle {
                self.found = true;
            }
            if !self.found {
                visit::visit_path_segment(self, seg);
            }
        }
    }
    let mut finder = TypeIdentFinder {
        needle,
        found: false,
    };
    finder.visit_type(ty);
    finder.found
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LogicalOp {
    And,
    Or,
}

/// Visits a single function body to compute SonarSource cognitive complexity, control-flow
/// nesting depth, panic/unsafe/allow/VFS-open counts, while delegating nested items back to
/// the parent [`FileAstVisitor`].
struct FnBodyVisitor<'a, 'b> {
    parent: &'a mut FileAstVisitor<'b>,
    nesting: usize,
    max_ctrl_depth: usize,
    cog: usize,
    logical_op: Option<LogicalOp>,
}

impl<'a, 'b> FnBodyVisitor<'a, 'b> {
    fn new(parent: &'a mut FileAstVisitor<'b>) -> Self {
        Self {
            parent,
            nesting: 0,
            max_ctrl_depth: 0,
            cog: 0,
            logical_op: None,
        }
    }

    fn enter_nested(&mut self, f: impl FnOnce(&mut Self)) {
        self.nesting += 1;
        if self.nesting > self.max_ctrl_depth {
            self.max_ctrl_depth = self.nesting;
        }
        let saved_logic = self.logical_op;
        self.logical_op = None;
        f(self);
        self.logical_op = saved_logic;
        self.nesting -= 1;
    }

    fn visit_if_chain(&mut self, expr_if: &syn::ExprIf, is_else_if: bool) {
        self.parent.disallowed_allows += count_disallowed_allows(&expr_if.attrs);
        if is_else_if {
            // `else if` adds +1 without an extra nesting increment (SonarSource rule).
            self.cog += 1;
        } else {
            self.cog += 1 + self.nesting;
        }
        let saved_logic = self.logical_op;
        self.logical_op = None;
        self.visit_expr(&expr_if.cond);
        self.logical_op = saved_logic;

        self.enter_nested(|v| v.visit_block(&expr_if.then_branch));

        if let Some((_, else_expr)) = &expr_if.else_branch {
            match else_expr.as_ref() {
                syn::Expr::If(nested_if) => self.visit_if_chain(nested_if, true),
                other => {
                    self.cog += 1;
                    self.enter_nested(|v| v.visit_expr(other));
                }
            }
        }
    }
}

impl<'ast> Visit<'ast> for FnBodyVisitor<'_, '_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        // Delegate nested `fn` / `impl` / `mod` / `struct` items to the file-level visitor so
        // their own complexity and test-cfg gates are accounted independently.
        self.parent.visit_item(item);
    }

    fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
        if let syn::Stmt::Local(local) = stmt {
            self.parent.disallowed_allows += count_disallowed_allows(&local.attrs);
            if let Some(init) = &local.init
                && let Some((_, diverge)) = &init.diverge
            {
                self.cog += 1 + self.nesting;
                let saved_logic = self.logical_op;
                self.logical_op = None;
                self.visit_expr(&init.expr);
                self.logical_op = saved_logic;
                self.enter_nested(|v| v.visit_expr(diverge));
                return;
            }
        } else if let syn::Stmt::Macro(stmt_mac) = stmt {
            self.parent.disallowed_allows += count_disallowed_allows(&stmt_mac.attrs);
            if stmt_mac.mac.path.segments.last().is_some_and(|s| {
                matches!(
                    s.ident.to_string().as_str(),
                    "panic" | "todo" | "unimplemented"
                )
            }) {
                self.parent.panics += 1;
            }
        }
        visit::visit_stmt(self, stmt);
    }

    fn visit_expr_if(&mut self, expr_if: &'ast syn::ExprIf) {
        self.visit_if_chain(expr_if, false);
    }

    fn visit_expr_match(&mut self, expr_match: &'ast syn::ExprMatch) {
        self.parent.disallowed_allows += count_disallowed_allows(&expr_match.attrs);
        self.cog += 1 + self.nesting;
        let saved_logic = self.logical_op;
        self.logical_op = None;
        self.visit_expr(&expr_match.expr);
        self.logical_op = saved_logic;
        self.enter_nested(|v| {
            for arm in &expr_match.arms {
                v.parent.disallowed_allows += count_disallowed_allows(&arm.attrs);
                if let Some((_, guard)) = &arm.guard {
                    v.cog += 1 + v.nesting;
                    v.logical_op = None;
                    v.visit_expr(guard);
                }
                v.logical_op = None;
                v.visit_expr(&arm.body);
            }
        });
    }

    fn visit_expr_for_loop(&mut self, node: &'ast syn::ExprForLoop) {
        self.parent.disallowed_allows += count_disallowed_allows(&node.attrs);
        self.cog += 1 + self.nesting;
        self.visit_expr(&node.expr);
        self.enter_nested(|v| v.visit_block(&node.body));
    }

    fn visit_expr_while(&mut self, node: &'ast syn::ExprWhile) {
        self.parent.disallowed_allows += count_disallowed_allows(&node.attrs);
        self.cog += 1 + self.nesting;
        let saved_logic = self.logical_op;
        self.logical_op = None;
        self.visit_expr(&node.cond);
        self.logical_op = saved_logic;
        self.enter_nested(|v| v.visit_block(&node.body));
    }

    fn visit_expr_loop(&mut self, node: &'ast syn::ExprLoop) {
        self.parent.disallowed_allows += count_disallowed_allows(&node.attrs);
        self.cog += 1 + self.nesting;
        self.enter_nested(|v| v.visit_block(&node.body));
    }

    fn visit_expr_closure(&mut self, node: &'ast syn::ExprClosure) {
        self.parent.disallowed_allows += count_disallowed_allows(&node.attrs);
        self.enter_nested(|v| v.visit_expr(&node.body));
    }

    fn visit_expr_break(&mut self, node: &'ast syn::ExprBreak) {
        if node.label.is_some() {
            self.cog += 1;
        }
        visit::visit_expr_break(self, node);
    }

    fn visit_expr_continue(&mut self, node: &'ast syn::ExprContinue) {
        if node.label.is_some() {
            self.cog += 1;
        }
        visit::visit_expr_continue(self, node);
    }

    fn visit_expr_binary(&mut self, node: &'ast syn::ExprBinary) {
        let op = match node.op {
            syn::BinOp::And(_) => Some(LogicalOp::And),
            syn::BinOp::Or(_) => Some(LogicalOp::Or),
            _ => None,
        };
        if let Some(cur_op) = op {
            let prev = self.logical_op;
            if prev != Some(cur_op) {
                self.cog += 1;
            }
            self.logical_op = Some(cur_op);
            self.visit_expr(&node.left);
            self.logical_op = Some(cur_op);
            self.visit_expr(&node.right);
            self.logical_op = prev;
        } else {
            let prev = self.logical_op;
            self.logical_op = None;
            self.visit_expr(&node.left);
            self.visit_expr(&node.right);
            self.logical_op = prev;
        }
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        self.parent.disallowed_allows += count_disallowed_allows(&call.attrs);
        let prev = self.logical_op;
        self.logical_op = None;
        visit::visit_expr_call(self, call);
        self.logical_op = prev;
    }

    fn visit_expr_unsafe(&mut self, node: &'ast syn::ExprUnsafe) {
        self.parent.unsafe_cnt += 1;
        self.parent.disallowed_allows += count_disallowed_allows(&node.attrs);
        visit::visit_expr_unsafe(self, node);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        self.parent.disallowed_allows += count_disallowed_allows(&call.attrs);
        let name = call.method.to_string();
        if name == "unwrap" || name == "expect" {
            self.parent.panics += 1;
        } else if self.parent.count_vfs && name == "open_read" {
            self.parent.direct_vfs_handles += 1;
        }
        let prev = self.logical_op;
        self.logical_op = None;
        visit::visit_expr_method_call(self, call);
        self.logical_op = prev;
    }

    fn visit_expr_macro(&mut self, node: &'ast syn::ExprMacro) {
        self.parent.disallowed_allows += count_disallowed_allows(&node.attrs);
        if node.mac.path.segments.last().is_some_and(|s| {
            matches!(
                s.ident.to_string().as_str(),
                "panic" | "todo" | "unimplemented"
            )
        }) {
            self.parent.panics += 1;
        }
        visit::visit_expr_macro(self, node);
    }
}

struct FileAstVisitor<'a> {
    code_lines: &'a [bool],
    count_vfs: bool,
    excluded_line_ranges: Vec<(usize, usize)>,
    fns: Vec<FnMetrics>,
    panics: usize,
    unsafe_cnt: usize,
    disallowed_allows: usize,
    direct_vfs_handles: usize,
}

impl<'a> FileAstVisitor<'a> {
    fn count_lines_in_range(&self, start_line: usize, end_line: usize) -> usize {
        let lo = start_line.min(self.code_lines.len().saturating_sub(1));
        let hi = end_line.min(self.code_lines.len().saturating_sub(1));
        if lo > hi {
            return 0;
        }
        self.code_lines[lo..=hi].iter().filter(|&&b| b).count()
    }

    fn visit_fn_body(
        &mut self,
        attrs: &[syn::Attribute],
        sig: &syn::Signature,
        block: &syn::Block,
    ) {
        let start = attrs_start_line(attrs, sig.fn_token.span.start().line);
        let end = block.brace_token.span.close().end().line;
        if has_test_cfg_attr(attrs) {
            self.excluded_line_ranges.push((start, end));
            return;
        }
        self.disallowed_allows += count_disallowed_allows(attrs);
        if sig.unsafety.is_some() {
            self.unsafe_cnt += 1;
        }
        let fn_start = sig.fn_token.span.start().line;
        let loc = self.count_lines_in_range(fn_start, end);
        let mut body_v = FnBodyVisitor::new(self);
        body_v.visit_block(block);
        let cog_complexity = body_v.cog;
        let max_ctrl_depth = body_v.max_ctrl_depth;
        self.fns.push(FnMetrics {
            name: sig.ident.to_string(),
            start_line: fn_start,
            loc,
            cog_complexity,
            max_ctrl_depth,
        });
    }
}

impl<'ast> Visit<'ast> for FileAstVisitor<'_> {
    fn visit_file(&mut self, file: &'ast syn::File) {
        self.disallowed_allows += count_disallowed_allows(&file.attrs);
        visit::visit_file(self, file);
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if has_test_cfg_attr(&item.attrs) {
            let start = attrs_start_line(&item.attrs, item.mod_token.span.start().line);
            let end = item
                .content
                .as_ref()
                .map(|(brace, _)| brace.span.close().end().line)
                .or_else(|| item.semi.as_ref().map(|s| s.span.end().line))
                .unwrap_or(start);
            self.excluded_line_ranges.push((start, end));
            return;
        }
        self.disallowed_allows += count_disallowed_allows(&item.attrs);
        visit::visit_item_mod(self, item);
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        self.visit_fn_body(&item.attrs, &item.sig, &item.block);
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if has_test_cfg_attr(&item.attrs) {
            let start = attrs_start_line(&item.attrs, item.impl_token.span.start().line);
            let end = item.brace_token.span.close().end().line;
            self.excluded_line_ranges.push((start, end));
            return;
        }
        self.disallowed_allows += count_disallowed_allows(&item.attrs);
        if item.unsafety.is_some() {
            self.unsafe_cnt += 1;
        }
        visit::visit_item_impl(self, item);
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        self.visit_fn_body(&item.attrs, &item.sig, &item.block);
    }

    fn visit_item_trait(&mut self, item: &'ast syn::ItemTrait) {
        if has_test_cfg_attr(&item.attrs) {
            let start = attrs_start_line(&item.attrs, item.trait_token.span.start().line);
            let end = item.brace_token.span.close().end().line;
            self.excluded_line_ranges.push((start, end));
            return;
        }
        self.disallowed_allows += count_disallowed_allows(&item.attrs);
        if item.unsafety.is_some() {
            self.unsafe_cnt += 1;
        }
        visit::visit_item_trait(self, item);
    }

    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        if let Some(block) = &item.default {
            self.visit_fn_body(&item.attrs, &item.sig, block);
        }
    }

    fn visit_item_struct(&mut self, item: &'ast syn::ItemStruct) {
        if has_test_cfg_attr(&item.attrs) {
            let start = attrs_start_line(&item.attrs, item.struct_token.span.start().line);
            let end = match &item.fields {
                syn::Fields::Named(f) => f.brace_token.span.close().end().line,
                syn::Fields::Unnamed(f) => item.semi_token.as_ref().map_or_else(
                    || f.paren_token.span.close().end().line,
                    |s| s.span.end().line,
                ),
                syn::Fields::Unit => item
                    .semi_token
                    .as_ref()
                    .map_or(start, |s| s.span.end().line),
            };
            self.excluded_line_ranges.push((start, end));
            return;
        }
        self.disallowed_allows += count_disallowed_allows(&item.attrs);
        visit::visit_item_struct(self, item);
    }

    fn visit_item_enum(&mut self, item: &'ast syn::ItemEnum) {
        if has_test_cfg_attr(&item.attrs) {
            let start = attrs_start_line(&item.attrs, item.enum_token.span.start().line);
            let end = item.brace_token.span.close().end().line;
            self.excluded_line_ranges.push((start, end));
            return;
        }
        self.disallowed_allows += count_disallowed_allows(&item.attrs);
        visit::visit_item_enum(self, item);
    }

    fn visit_item_const(&mut self, item: &'ast syn::ItemConst) {
        if has_test_cfg_attr(&item.attrs) {
            let start = attrs_start_line(&item.attrs, item.const_token.span.start().line);
            let end = item.semi_token.span.end().line;
            self.excluded_line_ranges.push((start, end));
            return;
        }
        self.disallowed_allows += count_disallowed_allows(&item.attrs);
        visit::visit_item_const(self, item);
    }

    fn visit_item_static(&mut self, item: &'ast syn::ItemStatic) {
        if has_test_cfg_attr(&item.attrs) {
            let start = attrs_start_line(&item.attrs, item.static_token.span.start().line);
            let end = item.semi_token.span.end().line;
            self.excluded_line_ranges.push((start, end));
            return;
        }
        self.disallowed_allows += count_disallowed_allows(&item.attrs);
        visit::visit_item_static(self, item);
    }

    fn visit_field(&mut self, field: &'ast syn::Field) {
        if self.count_vfs && type_mentions_ident(&field.ty, "VfsReadFile") {
            self.direct_vfs_handles += 1;
        }
        visit::visit_field(self, field);
    }
}

/// Returns the index after a `#[doc = ...]` or `#![doc = ...]` attribute, if present at `toks[i..]`.
fn skip_doc_attr(toks: &[Tok], i: usize) -> Option<usize> {
    if !toks[i].is_punct('#') {
        return None;
    }
    let bracket = if i + 1 < toks.len() && toks[i + 1].is_punct('!') {
        i + 2
    } else {
        i + 1
    };
    let close = toks.get(bracket)?.opens('[')?;
    if bracket + 2 < close && toks[bracket + 1].is_ident("doc") && toks[bracket + 2].is_punct('=') {
        return Some(close + 1);
    }
    None
}

fn extract_norm_tokens(
    text: &str,
    excluded_ranges: &[(usize, usize)],
) -> Result<Vec<String>, String> {
    let toks = lex(text)?;
    let in_excluded = |line: usize| {
        excluded_ranges
            .iter()
            .any(|&(first, last)| (first..=last).contains(&line))
    };

    let mut prod_toks: Vec<&Tok> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        if in_excluded(toks[i].line) {
            i += 1;
            continue;
        }
        if let Some(next_i) = skip_doc_attr(&toks, i) {
            i = next_i;
            continue;
        }
        prod_toks.push(&toks[i]);
        i += 1;
    }

    let mut close_of: Vec<Option<usize>> = vec![None; prod_toks.len()];
    let mut stack: Vec<usize> = Vec::new();
    for (idx, tok) in prod_toks.iter().enumerate() {
        match tok.kind {
            Kind::Open(_, _) => stack.push(idx),
            Kind::Close(_) => {
                if let Some(open_idx) = stack.pop() {
                    close_of[open_idx] = Some(idx);
                }
            }
            _ => {}
        }
    }

    let n = prod_toks.len();
    let mut norm_tokens = Vec::with_capacity(n);
    let mut k = 0;
    while k < n {
        if prod_toks[k].is_ident("use") {
            let prev_ok = k == 0
                || matches!(
                    prod_toks[k - 1].kind,
                    Kind::Punct(';') | Kind::Close('}') | Kind::Close(']') | Kind::Close(')')
                )
                || prod_toks[k - 1].is_ident("pub");
            if prev_ok {
                let mut j = k + 1;
                while j < n {
                    if let Some(close) = close_of[j] {
                        j = close + 1;
                        continue;
                    }
                    if prod_toks[j].is_punct(';') {
                        j += 1;
                        break;
                    }
                    j += 1;
                }
                k = j;
                continue;
            }
        }
        let norm = match &prod_toks[k].kind {
            Kind::Ident(s) => {
                if RUST_KEYWORDS.binary_search(&s.as_str()).is_ok() {
                    s.clone()
                } else {
                    "ID".to_owned()
                }
            }
            Kind::Lit(_) => "LIT".to_owned(),
            Kind::Punct(c) | Kind::Open(c, _) | Kind::Close(c) => c.to_string(),
        };
        norm_tokens.push(norm);
        k += 1;
    }
    Ok(norm_tokens)
}

fn analyze_source(rel: &str, subsystem: &'static str, text: &str) -> Result<FileMetrics, String> {
    let ast = syn::parse_file(text).map_err(|e| format!("syn parse failed: {e}"))?;

    let mut code_lines = vec![false];
    for line in text.lines() {
        code_lines.push(is_code_line(line));
    }

    let count_vfs = subsystem != "log" && rel != "crates/rizzdb-lsm/src/files.rs";
    let mut visitor = FileAstVisitor {
        code_lines: &code_lines,
        count_vfs,
        excluded_line_ranges: Vec::new(),
        fns: Vec::new(),
        panics: 0,
        unsafe_cnt: 0,
        disallowed_allows: 0,
        direct_vfs_handles: 0,
    };
    visitor.visit_file(&ast);

    let in_excluded = |line: usize| {
        visitor
            .excluded_line_ranges
            .iter()
            .any(|&(first, last)| (first..=last).contains(&line))
    };
    let prod_loc = code_lines
        .iter()
        .enumerate()
        .skip(1)
        .filter(|&(line_no, &is_code)| is_code && !in_excluded(line_no))
        .count();

    let mem_bounded = text
        .lines()
        .enumerate()
        .filter(|&(idx, line)| !in_excluded(idx + 1) && line.contains("// mem-bounded:"))
        .count();

    let norm_tokens = extract_norm_tokens(text, &visitor.excluded_line_ranges)?;
    let max_ctrl_depth = visitor
        .fns
        .iter()
        .map(|f| f.max_ctrl_depth)
        .max()
        .unwrap_or(0);

    Ok(FileMetrics {
        rel: rel.to_owned(),
        subsystem,
        prod_loc,
        fns: visitor.fns,
        max_ctrl_depth,
        panics: visitor.panics,
        unsafe_cnt: visitor.unsafe_cnt,
        disallowed_allows: visitor.disallowed_allows,
        direct_vfs_handles: visitor.direct_vfs_handles,
        mem_bounded,
        norm_tokens,
    })
}

type ClonePairs = Vec<(String, String, usize)>;
type CloneStats = (BTreeMap<&'static str, (f64, f64)>, ClonePairs);

fn compute_clones(files: &[FileMetrics], shingle_len: usize) -> CloneStats {
    let mut tok_ids: HashMap<&str, u64> = HashMap::new();
    let base: u64 = 1_000_003;
    let mut pow_base: u64 = 1;
    for _ in 1..shingle_len {
        pow_base = pow_base.wrapping_mul(base);
    }

    let mut index: HashMap<u64, Vec<(usize, usize)>> = HashMap::new();
    for (f_idx, fm) in files.iter().enumerate() {
        let len = fm.norm_tokens.len();
        if len < shingle_len {
            continue;
        }
        let mut ids = Vec::with_capacity(len);
        for t in &fm.norm_tokens {
            let next_id = tok_ids.len() as u64 + 1;
            let id = *tok_ids.entry(t.as_str()).or_insert(next_id);
            ids.push(id);
        }
        let mut h: u64 = 0;
        for &id in &ids[..shingle_len] {
            h = h.wrapping_mul(base).wrapping_add(id);
        }
        index.entry(h).or_default().push((f_idx, 0));
        for pos in 1..=len - shingle_len {
            let out_id = ids[pos - 1];
            let in_id = ids[pos + shingle_len - 1];
            h = h
                .wrapping_sub(out_id.wrapping_mul(pow_base))
                .wrapping_mul(base)
                .wrapping_add(in_id);
            index.entry(h).or_default().push((f_idx, pos));
        }
    }

    let mut intra_marks: Vec<Vec<u8>> = files
        .iter()
        .map(|f| vec![0u8; f.norm_tokens.len()])
        .collect();
    let mut cross_marks: Vec<Vec<u8>> = files
        .iter()
        .map(|f| vec![0u8; f.norm_tokens.len()])
        .collect();
    let mut pair_counts: HashMap<(usize, usize), usize> = HashMap::new();

    for occs in index.values() {
        if occs.len() < 2 {
            continue;
        }
        let mut by_file: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for &(f_idx, pos) in occs {
            by_file.entry(f_idx).or_default().push(pos);
        }
        if by_file.len() == 1 {
            let positions = by_file.values().next().map_or(&[][..], Vec::as_slice);
            if positions
                .last()
                .zip(positions.first())
                .is_none_or(|(&last, &first)| last.saturating_sub(first) < shingle_len)
            {
                continue;
            }
        }

        let distinct_files: Vec<usize> = by_file.keys().copied().collect();
        let mut subsystems_hit: BTreeSet<&'static str> = BTreeSet::new();
        let mut files_per_sub: HashMap<&'static str, usize> = HashMap::new();
        for &f_idx in &distinct_files {
            let sub = files[f_idx].subsystem;
            subsystems_hit.insert(sub);
            *files_per_sub.entry(sub).or_default() += 1;
        }
        let is_cross = subsystems_hit.len() > 1;

        if (2..=12).contains(&distinct_files.len()) {
            for a_i in 0..distinct_files.len() {
                for b_i in (a_i + 1)..distinct_files.len() {
                    *pair_counts
                        .entry((distinct_files[a_i], distinct_files[b_i]))
                        .or_default() += 1;
                }
            }
        }

        for &(f_idx, pos) in occs {
            let sub = files[f_idx].subsystem;
            let same_file_non_overlap = by_file.get(&f_idx).is_some_and(|ps| {
                ps.last()
                    .zip(ps.first())
                    .is_some_and(|(&last, &first)| last.saturating_sub(first) >= shingle_len)
            });
            let has_intra =
                files_per_sub.get(sub).copied().unwrap_or(0) > 1 || same_file_non_overlap;
            if has_intra {
                intra_marks[f_idx][pos..pos + shingle_len].fill(1);
            }
            if is_cross {
                cross_marks[f_idx][pos..pos + shingle_len].fill(1);
            }
        }
    }

    let mut sub_totals: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut sub_intra: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut sub_cross: BTreeMap<&'static str, usize> = BTreeMap::new();
    for (f_idx, fm) in files.iter().enumerate() {
        *sub_totals.entry(fm.subsystem).or_default() += fm.norm_tokens.len();
        *sub_intra.entry(fm.subsystem).or_default() +=
            intra_marks[f_idx].iter().filter(|&&b| b != 0).count();
        *sub_cross.entry(fm.subsystem).or_default() +=
            cross_marks[f_idx].iter().filter(|&&b| b != 0).count();
    }

    let mut dup_pcts = BTreeMap::new();
    for sub in SUBSYSTEMS {
        let tot = sub_totals.get(sub.slug).copied().unwrap_or(0);
        if tot == 0 {
            dup_pcts.insert(sub.slug, (0.0, 0.0));
        } else {
            #[allow(clippy::cast_precision_loss)]
            let intra = 100.0 * sub_intra.get(sub.slug).copied().unwrap_or(0) as f64 / tot as f64;
            #[allow(clippy::cast_precision_loss)]
            let cross = 100.0 * sub_cross.get(sub.slug).copied().unwrap_or(0) as f64 / tot as f64;
            dup_pcts.insert(sub.slug, (intra, cross));
        }
    }

    let mut pairs: Vec<((usize, usize), usize)> = pair_counts.into_iter().collect();
    pairs.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| files[a.0.0].rel.cmp(&files[b.0.0].rel))
            .then_with(|| files[a.0.1].rel.cmp(&files[b.0.1].rel))
    });
    let top_pairs = pairs
        .into_iter()
        .take(12)
        .map(|((a, b), c)| (files[a].rel.clone(), files[b].rel.clone(), c))
        .collect();

    (dup_pcts, top_pairs)
}

fn percentile(mut values: Vec<usize>, pct: f64) -> usize {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let idx = (((pct / 100.0) * values.len() as f64).ceil() as usize)
        .saturating_sub(1)
        .min(values.len() - 1);
    values[idx]
}

#[allow(clippy::too_many_arguments, clippy::cast_precision_loss)]
fn compute_det_struct_score(
    prod_loc: usize,
    big_file_loc_share: f64,
    max_file_loc: usize,
    fn_count: usize,
    p95_fn_loc: usize,
    p95_cog: usize,
    fns_high_cog: usize,
    dup_intra_pct: f64,
    dup_cross_pct: f64,
    panics: usize,
    oracle_gaps: usize,
) -> f64 {
    let mut score = 10.0;
    // 1. File modularity (max -2.5)
    score -= (2.0 * big_file_loc_share).min(2.0);
    if max_file_loc > 3000 {
        score -= 0.5;
    }
    // 2. Function cognitive complexity & size (max -2.0)
    score -= (0.04 * p95_cog.saturating_sub(15) as f64).min(1.0);
    score -= (0.01 * p95_fn_loc.saturating_sub(60) as f64).min(0.5);
    if fn_count > 0 && (fns_high_cog as f64 / fn_count as f64) > 0.05 {
        score -= 0.5;
    }
    // 3. DRY-ness (60-token normalized clones; 3% baseline tolerance; max -3.0)
    let dup_eff = dup_intra_pct + 0.5 * dup_cross_pct;
    score -= (0.08 * (dup_eff - 3.0).max(0.0)).min(3.0);
    // 4. Static panic/unwrap surface density (per 10k prod LOC; max -1.0)
    let density = if prod_loc > 0 {
        10_000.0 * panics as f64 / prod_loc as f64
    } else {
        0.0
    };
    score -= (0.18 * (1.0 + density).log2()).min(1.0);
    // 5. Applicable oracle blind spots (max -1.5)
    score -= (0.50 * oracle_gaps as f64).min(1.5);
    (score.clamp(0.0, 10.0) * 10.0).round() / 10.0
}

fn fmt_commas(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        let rem = s.len() - i;
        if i > 0 && rem.is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

struct SubsystemReport {
    slug: &'static str,
    title: &'static str,
    files: usize,
    prod_loc: usize,
    big_files: usize,
    max_file_loc: usize,
    max_file_rel: String,
    fns: usize,
    p95_fn_loc: usize,
    fns_gt_100: usize,
    p95_cog: usize,
    fns_high_cog: usize,
    max_ctrl_depth: usize,
    dup_intra_pct: f64,
    dup_cross_pct: f64,
    panics: usize,
    unsafe_cnt: usize,
    disallowed_allows: usize,
    direct_vfs_handles: usize,
    mem_bounded: usize,
    oracles: [&'static str; 7],
    oracle_gaps: usize,
    det_struct: f64,
    prep_findings: usize,
    soundness: Option<f64>,
    design: Option<f64>,
    reviewed_date: Option<String>,
    reviewed_commit: Option<String>,
    review_doc: Option<String>,
    review_churn_lines: Option<usize>,
    review_churn_pct: Option<f64>,
    review_due: bool,
    status: &'static str,
    top_files: Vec<(String, usize, usize)>,
    top_fns_loc: Vec<(String, String, usize, usize, usize)>,
    top_fns_cog: Vec<(String, String, usize, usize, usize)>,
}

struct FullReport {
    subsystems: Vec<SubsystemReport>,
    top_clone_pairs: Vec<(String, String, usize)>,
    review_churn_threshold_pct: f64,
    churn_since_override: Option<String>,
}

const BASELINE_REL_PATH: &str = "docs/project/health-baseline.json";
const HEALTH_DOC_REL_PATH: &str = "docs/project/health.md";
const CODE_FINDINGS_REL_PATH: &str = "docs/project/code-findings.md";
const HEALTH_DOC_BEGIN_MARKER: &str = "<!-- BEGIN GENERATED SUBSYSTEM SCORECARD -->";
const HEALTH_DOC_END_MARKER: &str = "<!-- END GENERATED SUBSYSTEM SCORECARD -->";
const DET_STRUCT_TOLERANCE: f64 = 0.2;
const DEFAULT_REVIEW_CHURN_THRESHOLD_PCT: f64 = 25.0;

#[derive(Clone, Debug, PartialEq)]
struct BaselineEntry {
    det_struct: f64,
    big_files: usize,
    direct_vfs_handles: usize,
    mem_bounded: usize,
    soundness: f64,
    design: f64,
    reviewed_date: String,
    reviewed_commit: String,
    review_doc: String,
}

#[derive(Clone, Debug, PartialEq)]
struct BaselineFile {
    det_struct_tolerance: f64,
    review_churn_threshold_pct: f64,
    subsystems: BTreeMap<String, BaselineEntry>,
}

fn derive_status(
    soundness: Option<f64>,
    design: Option<f64>,
    det_struct: f64,
    prep_findings: usize,
) -> &'static str {
    if let (Some(s), Some(d)) = (soundness, design) {
        if s < 6.0 && d < 5.5 {
            "Rewrite"
        } else if s < 7.0 {
            "Harden"
        } else if d < 7.0 || det_struct < 5.5 || prep_findings > 0 {
            "Prep on touch"
        } else {
            "Healthy"
        }
    } else if det_struct < 5.5 || prep_findings > 0 {
        "Prep on touch"
    } else {
        "Healthy"
    }
}

fn parse_prep_findings(raw: &str) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    let mut in_prep = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(heading) = trimmed.strip_prefix("## ") {
            in_prep = heading.trim() == "Prep on touch";
            continue;
        }
        if !in_prep {
            continue;
        }
        let Some(rest) = line.strip_prefix("- ") else {
            continue;
        };
        if let Some(open) = rest.find('[')
            && let Some(close_rel) = rest[open + 1..].find(']')
        {
            let slug = rest[open + 1..open + 1 + close_rel].trim();
            if !slug.is_empty() {
                *counts.entry(slug.to_owned()).or_insert(0) += 1;
            }
        }
    }
    counts
}

fn load_prep_findings(root: &Path) -> BTreeMap<String, usize> {
    let path = root.join(CODE_FINDINGS_REL_PATH);
    std::fs::read_to_string(path)
        .map(|raw| parse_prep_findings(&raw))
        .unwrap_or_default()
}

fn is_test_only_path(rel: &str, test_set: &HashSet<&str>) -> bool {
    if test_set.contains(rel) {
        return true;
    }
    rel.contains("/tests/")
        || rel.ends_with("_tests.rs")
        || rel.ends_with("_test.rs")
        || rel.ends_with("/tests.rs")
        || rel.ends_with("/test.rs")
}

fn classify_prod_diff_path(rel: &str, test_set: &HashSet<&str>) -> Option<&'static str> {
    if !rel.ends_with(".rs") || is_support_file(rel) || is_test_only_path(rel, test_set) {
        return None;
    }
    classify_subsystem(rel)
}

/// Parses `git diff --numstat -z -M` output into changed line counts (`sum(max(add, del))`)
/// per core subsystem.
fn parse_git_numstat_z(bytes: &[u8], test_set: &HashSet<&str>) -> BTreeMap<&'static str, usize> {
    let mut out = BTreeMap::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(nul_rel) = bytes[i..].iter().position(|&b| b == 0) else {
            break;
        };
        let entry = &bytes[i..i + nul_rel];
        i += nul_rel + 1;
        if entry.is_empty() {
            continue;
        }
        let Ok(header) = std::str::from_utf8(entry) else {
            continue;
        };
        let mut parts = header.splitn(3, '\t');
        let (Some(add_s), Some(del_s), Some(path_part)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let (old_path, new_path) = if path_part.is_empty() {
            // Rename/copy record: followed by two NUL-terminated paths (old, then new).
            let Some(old_end) = bytes[i..].iter().position(|&b| b == 0) else {
                break;
            };
            let old = std::str::from_utf8(&bytes[i..i + old_end]).unwrap_or("");
            i += old_end + 1;
            let Some(new_end) = bytes[i..].iter().position(|&b| b == 0) else {
                break;
            };
            let new = std::str::from_utf8(&bytes[i..i + new_end]).unwrap_or("");
            i += new_end + 1;
            (Some(old), new)
        } else {
            (None, path_part)
        };
        let (Ok(added), Ok(deleted)) = (add_s.parse::<usize>(), del_s.parse::<usize>()) else {
            continue;
        };
        let changed = added.max(deleted);
        if changed == 0 {
            continue;
        }
        let slug = classify_prod_diff_path(new_path, test_set)
            .or_else(|| old_path.and_then(|p| classify_prod_diff_path(p, test_set)));
        if let Some(slug) = slug {
            *out.entry(slug).or_insert(0) += changed;
        }
    }
    out
}

fn git_churn_by_subsystem(
    root: &Path,
    rev: &str,
    test_set: &HashSet<&str>,
    strict: bool,
) -> Result<Option<BTreeMap<&'static str, usize>>, String> {
    let verify = Command::new("git")
        .arg("-C")
        .arg(root)
        .arg("cat-file")
        .arg("-e")
        .arg(format!("{rev}^{{commit}}"))
        .output()
        .map_err(|e| format!("git cat-file failed: {e}"))?;
    if !verify.status.success() {
        if strict {
            return Err(format!(
                "git revision `{rev}` is not present in local history (fetch more history or pass a reachable commit)"
            ));
        }
        return Ok(None);
    }
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "diff",
            "--numstat",
            "-z",
            "-M",
            &format!("{rev}..HEAD"),
            "--",
            "crates",
        ])
        .output()
        .map_err(|e| format!("git diff --numstat failed: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if strict {
            return Err(format!("git diff {rev}..HEAD failed: {}", stderr.trim()));
        }
        return Ok(None);
    }
    Ok(Some(parse_git_numstat_z(&output.stdout, test_set)))
}

fn load_optional_baseline(root: &Path) -> Result<Option<BaselineFile>, String> {
    let path = root.join(BASELINE_REL_PATH);
    if !path.is_file() {
        return Ok(None);
    }
    let raw =
        std::fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    parse_baseline(&raw).map(Some)
}

fn build_report(
    root: &Path,
    since_override: Option<&str>,
    compute_churn: bool,
) -> Result<FullReport, String> {
    let tracked = working_tree_rust_files(root)?;
    let test_set: HashSet<&str> = test_files(&tracked).into_iter().collect();
    let prod_files = collect_prod_files(root)?;
    let mut metrics = Vec::with_capacity(prod_files.len());
    for (rel, sub) in &prod_files {
        let text = std::fs::read_to_string(root.join(rel))
            .map_err(|e| format!("cannot read {rel}: {e}"))?;
        let fm = analyze_source(rel, sub, &text).map_err(|e| format!("{rel}: {e}"))?;
        metrics.push(fm);
    }
    let (dup_pcts, top_clone_pairs) = compute_clones(&metrics, SHINGLE_LEN);

    let baseline = load_optional_baseline(root)?;
    let threshold_pct = baseline
        .as_ref()
        .map_or(DEFAULT_REVIEW_CHURN_THRESHOLD_PCT, |b| {
            b.review_churn_threshold_pct
        });
    let prep_counts = load_prep_findings(root);

    let mut churn_cache: HashMap<String, Option<BTreeMap<&'static str, usize>>> = HashMap::new();
    let override_churn = if compute_churn {
        if let Some(rev) = since_override {
            Some(git_churn_by_subsystem(root, rev, &test_set, true)?)
        } else {
            None
        }
    } else {
        None
    };

    let mut by_sub: BTreeMap<&'static str, Vec<&FileMetrics>> = BTreeMap::new();
    for fm in &metrics {
        by_sub.entry(fm.subsystem).or_default().push(fm);
    }

    let mut subsystems = Vec::with_capacity(SUBSYSTEMS.len());
    for sub in SUBSYSTEMS {
        let fms = by_sub.get(sub.slug).map_or(&[][..], Vec::as_slice);
        let prod_loc: usize = fms.iter().map(|f| f.prod_loc).sum();
        let big_files = fms
            .iter()
            .filter(|f| f.prod_loc > BIG_FILE_THRESHOLD)
            .count();
        let big_file_loc: usize = fms
            .iter()
            .filter(|f| f.prod_loc > BIG_FILE_THRESHOLD)
            .map(|f| f.prod_loc)
            .sum();
        #[allow(clippy::cast_precision_loss)]
        let big_file_loc_share = if prod_loc > 0 {
            big_file_loc as f64 / prod_loc as f64
        } else {
            0.0
        };
        let max_fm = fms.iter().max_by_key(|f| f.prod_loc).copied();

        let mut all_fns: Vec<(String, String, usize, usize, usize)> = Vec::new();
        for f in fms {
            for fm in &f.fns {
                all_fns.push((
                    f.rel.clone(),
                    fm.name.clone(),
                    fm.start_line,
                    fm.loc,
                    fm.cog_complexity,
                ));
            }
        }
        let fn_lengths: Vec<usize> = all_fns.iter().map(|x| x.3).collect();
        let fn_cogs: Vec<usize> = all_fns.iter().map(|x| x.4).collect();
        let p95_fn_loc = percentile(fn_lengths, 95.0);
        let p95_cog = percentile(fn_cogs, 95.0);
        let fns_gt_100 = all_fns.iter().filter(|x| x.3 > LONG_FN_THRESHOLD).count();
        let fns_high_cog = all_fns.iter().filter(|x| x.4 > HIGH_COG_THRESHOLD).count();
        let max_ctrl_depth = fms.iter().map(|f| f.max_ctrl_depth).max().unwrap_or(0);
        let panics: usize = fms.iter().map(|f| f.panics).sum();
        let unsafe_cnt: usize = fms.iter().map(|f| f.unsafe_cnt).sum();
        let disallowed_allows: usize = fms.iter().map(|f| f.disallowed_allows).sum();
        let direct_vfs_handles: usize = fms.iter().map(|f| f.direct_vfs_handles).sum();
        let mem_bounded: usize = fms.iter().map(|f| f.mem_bounded).sum();
        let (dup_intra, dup_cross) = dup_pcts.get(sub.slug).copied().unwrap_or((0.0, 0.0));
        let oracles = evaluate_oracles(root, sub)?;
        let oracle_gaps = oracles.iter().filter(|&&v| v == ".").count();

        let det_struct = compute_det_struct_score(
            prod_loc,
            big_file_loc_share,
            max_fm.map_or(0, |f| f.prod_loc),
            all_fns.len(),
            p95_fn_loc,
            p95_cog,
            fns_high_cog,
            dup_intra,
            dup_cross,
            panics,
            oracle_gaps,
        );

        let base_entry = baseline.as_ref().and_then(|b| b.subsystems.get(sub.slug));
        let soundness = base_entry.map(|e| e.soundness);
        let design = base_entry.map(|e| e.design);
        let reviewed_date = base_entry.map(|e| e.reviewed_date.clone());
        let reviewed_commit = base_entry.map(|e| e.reviewed_commit.clone());
        let review_doc = base_entry.map(|e| e.review_doc.clone());
        let prep_findings = prep_counts.get(sub.slug).copied().unwrap_or(0);

        let review_churn_lines = if !compute_churn {
            None
        } else if let Some(ref map_opt) = override_churn {
            map_opt
                .as_ref()
                .map(|m| m.get(sub.slug).copied().unwrap_or(0))
        } else if let Some(commit) = reviewed_commit.as_deref() {
            if !churn_cache.contains_key(commit) {
                let map_opt = git_churn_by_subsystem(root, commit, &test_set, false)?;
                churn_cache.insert(commit.to_owned(), map_opt);
            }
            churn_cache
                .get(commit)
                .and_then(Option::as_ref)
                .map(|m| m.get(sub.slug).copied().unwrap_or(0))
        } else {
            None
        };

        #[allow(clippy::cast_precision_loss)]
        let review_churn_pct =
            review_churn_lines.map(|lines| round1(100.0 * lines as f64 / prod_loc.max(1) as f64));
        let review_due = review_churn_pct.is_some_and(|pct| pct + 1e-9 >= threshold_pct);
        let status = derive_status(soundness, design, det_struct, prep_findings);

        let mut top_files: Vec<(String, usize, usize)> = fms
            .iter()
            .map(|f| (f.rel.clone(), f.prod_loc, f.panics))
            .collect();
        top_files.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        top_files.truncate(5);

        let mut by_loc = all_fns.clone();
        by_loc.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0)));
        let top_fns_loc = by_loc.into_iter().take(5).collect();

        all_fns.sort_by(|a, b| {
            b.4.cmp(&a.4)
                .then_with(|| b.3.cmp(&a.3))
                .then_with(|| a.0.cmp(&b.0))
        });
        let top_fns_cog = all_fns.into_iter().take(5).collect();

        subsystems.push(SubsystemReport {
            slug: sub.slug,
            title: sub.title,
            files: fms.len(),
            prod_loc,
            big_files,
            max_file_loc: max_fm.map_or(0, |f| f.prod_loc),
            max_file_rel: max_fm.map_or_else(String::new, |f| f.rel.clone()),
            fns: fms.iter().map(|f| f.fns.len()).sum(),
            p95_fn_loc,
            fns_gt_100,
            p95_cog,
            fns_high_cog,
            max_ctrl_depth,
            dup_intra_pct: round1(dup_intra),
            dup_cross_pct: round1(dup_cross),
            panics,
            unsafe_cnt,
            disallowed_allows,
            direct_vfs_handles,
            mem_bounded,
            oracles,
            oracle_gaps,
            det_struct,
            prep_findings,
            soundness,
            design,
            reviewed_date,
            reviewed_commit,
            review_doc,
            review_churn_lines,
            review_churn_pct,
            review_due,
            status,
            top_files,
            top_fns_loc,
            top_fns_cog,
        });
    }

    Ok(FullReport {
        subsystems,
        top_clone_pairs,
        review_churn_threshold_pct: threshold_pct,
        churn_since_override: since_override.map(str::to_owned),
    })
}

fn fmt_score_opt(v: Option<f64>) -> String {
    v.map_or_else(|| "—".to_owned(), |s| format!("{s:.1}"))
}

fn fmt_churn(r: &SubsystemReport) -> String {
    match r.review_churn_pct {
        Some(pct) if r.review_due => format!("**{pct:.1}%**"),
        Some(pct) => format!("{pct:.1}%"),
        None if r.reviewed_commit.is_some() => "shallow".to_owned(),
        None => "—".to_owned(),
    }
}

fn fmt_status_cell(r: &SubsystemReport) -> String {
    if r.review_due {
        format!("**{}** · *Review due*", r.status)
    } else {
        format!("**{}**", r.status)
    }
}

fn review_link_from_project_doc(date: Option<&str>, commit: &str, review_doc: &str) -> String {
    let rel = review_doc
        .strip_prefix("docs/")
        .map_or_else(|| review_doc.to_owned(), |rest| format!("../{rest}"));
    match date {
        Some(d) => format!("[{d} (`{commit}`)]({rel})"),
        None => format!("[`{commit}`]({rel})"),
    }
}

fn format_markdown(report: &FullReport, filter: Option<&str>) -> Result<String, String> {
    let rows: Vec<&SubsystemReport> = match filter {
        Some(slug) => {
            let matched: Vec<_> = report
                .subsystems
                .iter()
                .filter(|r| r.slug == slug)
                .collect();
            if matched.is_empty() {
                let valid: Vec<_> = SUBSYSTEMS.iter().map(|s| s.slug).collect();
                return Err(format!(
                    "unknown subsystem '{slug}' (valid: {})",
                    valid.join(", ")
                ));
            }
            matched
        }
        None => report.subsystems.iter().collect(),
    };

    let mut out = String::new();
    let _ = writeln!(
        out,
        "### Subsystem Project Health Report (syn AST + 60-token DRY + Review Freshness)\n"
    );
    if let Some(ref rev) = report.churn_since_override {
        let _ = writeln!(
            out,
            "_Churn measured since `{rev}` (review threshold: {:.0}%)._\n",
            report.review_churn_threshold_pct
        );
    }
    let _ = writeln!(
        out,
        "| Subsystem | Prod LOC | Files (>1.5k) | Max file | fn p95 (>100) | Cog p95 (>25) | Dup intra/cross % | VFS / MemBnd | Oracle gaps | Det-Struct | Sound | Design | Prep | Reviewed | Churn | Status |"
    );
    let _ = writeln!(
        out,
        "| --- | ---: | :---: | --- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | ---: | :---: | ---: | :--- |"
    );
    for r in &rows {
        let max_name = Path::new(&r.max_file_rel)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("-");
        let reviewed_cell = r.reviewed_date.as_deref().unwrap_or("—");
        let _ = writeln!(
            out,
            "| `{}` {} | {} | {} ({}) | {} `{}` | {} ({}) | {} ({}) | {:.1}% / {:.1}% | {} / {} | {} | **{:.1}** | {} | {} | {} | {} | {} | {} |",
            r.slug,
            r.title,
            fmt_commas(r.prod_loc),
            r.files,
            r.big_files,
            fmt_commas(r.max_file_loc),
            max_name,
            r.p95_fn_loc,
            r.fns_gt_100,
            r.p95_cog,
            r.fns_high_cog,
            r.dup_intra_pct,
            r.dup_cross_pct,
            r.direct_vfs_handles,
            r.mem_bounded,
            r.oracle_gaps,
            r.det_struct,
            fmt_score_opt(r.soundness),
            fmt_score_opt(r.design),
            r.prep_findings,
            reviewed_cell,
            fmt_churn(r),
            fmt_status_cell(r),
        );
    }

    if filter.is_none() {
        let tot_loc: usize = rows.iter().map(|r| r.prod_loc).sum();
        let tot_files: usize = rows.iter().map(|r| r.files).sum();
        let tot_big: usize = rows.iter().map(|r| r.big_files).sum();
        let tot_fns100: usize = rows.iter().map(|r| r.fns_gt_100).sum();
        let tot_high_cog: usize = rows.iter().map(|r| r.fns_high_cog).sum();
        let tot_vfs: usize = rows.iter().map(|r| r.direct_vfs_handles).sum();
        let tot_mem_bnd: usize = rows.iter().map(|r| r.mem_bounded).sum();
        let tot_gaps: usize = rows.iter().map(|r| r.oracle_gaps).sum();
        let tot_prep: usize = rows.iter().map(|r| r.prep_findings).sum();
        let _ = writeln!(
            out,
            "| **TOTAL ({} core crates)** | **{}** | **{} ({})** | — | **— ({})** | **— ({})** | — | **{} / {}** | **{}** | — | — | — | **{}** | — | — | — |",
            CORE_CRATES.len(),
            fmt_commas(tot_loc),
            tot_files,
            tot_big,
            tot_fns100,
            tot_high_cog,
            tot_vfs,
            tot_mem_bnd,
            tot_gaps,
            tot_prep,
        );

        let due: Vec<&SubsystemReport> = rows.iter().copied().filter(|r| r.review_due).collect();
        let shallow: Vec<&str> = rows
            .iter()
            .filter(|r| r.review_churn_pct.is_none() && r.reviewed_commit.is_some())
            .map(|r| r.slug)
            .collect();
        let _ = writeln!(
            out,
            "\n### Scoped Review Candidates (churn >= {:.0}%)\n",
            report.review_churn_threshold_pct
        );
        if due.is_empty() {
            let _ = writeln!(
                out,
                "None (all measured subsystems are below the {:.0}% churn threshold).",
                report.review_churn_threshold_pct
            );
        } else {
            for r in &due {
                let pct = r.review_churn_pct.unwrap_or(0.0);
                let lines = r.review_churn_lines.unwrap_or(0);
                let commit = r.reviewed_commit.as_deref().unwrap_or("—");
                let date_part = r
                    .reviewed_date
                    .as_deref()
                    .map_or_else(String::new, |d| format!(", last reviewed {d}"));
                let _ = writeln!(
                    out,
                    "- `{}` ({}): **{pct:.1}%** churn ({} lines) since `{}` (Soundness {}, Design {}{date_part})",
                    r.slug,
                    r.title,
                    fmt_commas(lines),
                    report.churn_since_override.as_deref().unwrap_or(commit),
                    fmt_score_opt(r.soundness),
                    fmt_score_opt(r.design),
                );
            }
        }
        if !shallow.is_empty() {
            let _ = writeln!(
                out,
                "\n_Shallow history note: reviewed commit not in local git history for `{}` — run `git fetch --unshallow` for cumulative review churn, or `cargo xtask health --since <milestone-base-commit>` for milestone-scoped churn._",
                shallow.join("`, `")
            );
        }

        let _ = writeln!(
            out,
            "\n### Oracle Coverage Matrix (`Y` verified, `.` applicable gap, `-` N/A)\n"
        );
        let _ = writeln!(out, "| Subsystem | {} |", ORACLE_HEADERS.join(" | "));
        let _ = writeln!(
            out,
            "| --- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |"
        );
        for r in &rows {
            let _ = writeln!(out, "| `{}` | {} |", r.slug, r.oracles.join(" | "));
        }
        if !report.top_clone_pairs.is_empty() {
            let _ = writeln!(
                out,
                "\n### Top Duplicated Production File Pairs (60-token normalized shingles)\n"
            );
            let _ = writeln!(out, "| File A | File B | Shared shingles |");
            let _ = writeln!(out, "| --- | --- | ---: |");
            for (a, b, c) in &report.top_clone_pairs {
                let _ = writeln!(out, "| `{a}` | `{b}` | {} |", fmt_commas(*c));
            }
        }
    } else if let Some(r) = rows.first() {
        if let (Some(commit), Some(doc)) = (r.reviewed_commit.as_deref(), r.review_doc.as_deref()) {
            let date_prefix = r
                .reviewed_date
                .as_deref()
                .map_or_else(String::new, |d| format!("{d} "));
            let _ = writeln!(
                out,
                "\n#### Independent Review Anchor for `{}`\n- Last review: {date_prefix}`{commit}` (`{doc}`), Soundness {}, Design {}, Churn: {}",
                r.slug,
                fmt_score_opt(r.soundness),
                fmt_score_opt(r.design),
                fmt_churn(r),
            );
        }
        let _ = writeln!(out, "\n#### Largest production files in `{}`", r.slug);
        for (rel, loc, panics) in &r.top_files {
            let _ = writeln!(
                out,
                "- `{rel}` — {} LOC ({panics} panic/unwrap sites)",
                fmt_commas(*loc)
            );
        }
        let _ = writeln!(
            out,
            "\n#### Highest cognitive-complexity functions in `{}`",
            r.slug
        );
        for (rel, name, line, loc, cog) in &r.top_fns_cog {
            let _ = writeln!(out, "- `{rel}:{line}` `{name}` — cog={cog}, {loc} LOC");
        }
        let _ = writeln!(out, "\n#### Longest production functions in `{}`", r.slug);
        for (rel, name, line, loc, cog) in &r.top_fns_loc {
            let _ = writeln!(out, "- `{rel}:{line}` `{name}` — {loc} LOC (cog={cog})");
        }
    }
    Ok(out)
}

fn format_health_doc_section(report: &FullReport) -> String {
    let mut out = String::new();
    let tot_loc: usize = report.subsystems.iter().map(|r| r.prod_loc).sum();
    let tot_gaps: usize = report.subsystems.iter().map(|r| r.oracle_gaps).sum();
    let _ = writeln!(
        out,
        "Measured via `cargo xtask health` (`syn` AST + 60-token DRY; `{}` core prod LOC, `{tot_gaps}` open oracle gaps), paired with independent blind review calibrations in [`docs/project/health-baseline.json`](health-baseline.json) and deferred debt in [Code & Architectural Findings](code-findings.md). Run `cargo xtask health` or `cargo xtask health --since <milestone-base>` for live per-subsystem review churn.\n",
        fmt_commas(tot_loc),
    );
    let _ = writeln!(
        out,
        "| Subsystem | Prod LOC | Files (>1.5k) | fn p95 (>100) | Cog p95 (>25) | Dup intra/cross | VFS / MemBnd | Oracle gaps | `Det-Struct` | `Soundness` | `Design` | Prep | Last review | Status |"
    );
    let _ = writeln!(
        out,
        "| --- | ---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | ---: | :---: | :--- |"
    );
    for r in &report.subsystems {
        let rev_cell = match (r.reviewed_commit.as_deref(), r.review_doc.as_deref()) {
            (Some(commit), Some(doc)) => {
                review_link_from_project_doc(r.reviewed_date.as_deref(), commit, doc)
            }
            (Some(commit), None) => match r.reviewed_date.as_deref() {
                Some(d) => format!("{d} (`{commit}`)"),
                None => format!("`{commit}`"),
            },
            _ => "—".to_owned(),
        };
        let _ = writeln!(
            out,
            "| `{}` {} | {} | {} ({}) | {} ({}) | {} ({}) | {:.1}% / {:.1}% | {} / {} | {} | **{:.1}** | **{}** | **{}** | {} | {} | **{}** |",
            r.slug,
            r.title,
            fmt_commas(r.prod_loc),
            r.files,
            r.big_files,
            r.p95_fn_loc,
            r.fns_gt_100,
            r.p95_cog,
            r.fns_high_cog,
            r.dup_intra_pct,
            r.dup_cross_pct,
            r.direct_vfs_handles,
            r.mem_bounded,
            r.oracle_gaps,
            r.det_struct,
            fmt_score_opt(r.soundness),
            fmt_score_opt(r.design),
            r.prep_findings,
            rev_cell,
            r.status,
        );
    }

    if !report.top_clone_pairs.is_empty() {
        let _ = writeln!(
            out,
            "\n### Top Measured DRY Clone Pairs (60-token normalized shingles)\n"
        );
        let _ = writeln!(out, "| File A | File B | Shared shingles |");
        let _ = writeln!(out, "| --- | --- | ---: |");
        for (a, b, c) in report.top_clone_pairs.iter().take(7) {
            let _ = writeln!(out, "| `{a}` | `{b}` | {} |", fmt_commas(*c));
        }
    }
    out
}

fn replace_generated_section(doc: &str, generated: &str) -> Result<String, String> {
    let Some(begin_pos) = doc.find(HEALTH_DOC_BEGIN_MARKER) else {
        return Err(format!(
            "{HEALTH_DOC_REL_PATH} is missing `{HEALTH_DOC_BEGIN_MARKER}`"
        ));
    };
    let after_begin = begin_pos + HEALTH_DOC_BEGIN_MARKER.len();
    let Some(end_rel) = doc[after_begin..].find(HEALTH_DOC_END_MARKER) else {
        return Err(format!(
            "{HEALTH_DOC_REL_PATH} is missing `{HEALTH_DOC_END_MARKER}`"
        ));
    };
    let end_pos = after_begin + end_rel;
    let mut out = String::with_capacity(doc.len() + generated.len());
    out.push_str(&doc[..after_begin]);
    out.push('\n');
    out.push_str(generated.trim_end());
    out.push('\n');
    out.push_str(&doc[end_pos..]);
    Ok(out)
}

fn format_json(report: &FullReport) -> Result<String, String> {
    let subs: Vec<JsonValue> = report
        .subsystems
        .iter()
        .map(|r| {
            let mut oracles = serde_json::Map::new();
            for (k, v) in ORACLE_KEYS.iter().zip(r.oracles.iter()) {
                oracles.insert((*k).to_owned(), json!(v));
            }
            json!({
                "slug": r.slug,
                "title": r.title,
                "files": r.files,
                "prod_loc": r.prod_loc,
                "big_files": r.big_files,
                "max_file_loc": r.max_file_loc,
                "max_file_rel": r.max_file_rel,
                "fns": r.fns,
                "p95_fn_loc": r.p95_fn_loc,
                "fns_gt_100": r.fns_gt_100,
                "p95_cog": r.p95_cog,
                "fns_high_cog": r.fns_high_cog,
                "max_ctrl_depth": r.max_ctrl_depth,
                "dup_intra_pct": r.dup_intra_pct,
                "dup_cross_pct": r.dup_cross_pct,
                "panics": r.panics,
                "unsafe": r.unsafe_cnt,
                "disallowed_allows": r.disallowed_allows,
                "direct_vfs_handles": r.direct_vfs_handles,
                "mem_bounded": r.mem_bounded,
                "oracles": oracles,
                "oracle_gaps": r.oracle_gaps,
                "det_struct": r.det_struct,
                "prep_findings": r.prep_findings,
                "soundness": r.soundness,
                "design": r.design,
                "reviewed_date": r.reviewed_date,
                "reviewed_commit": r.reviewed_commit,
                "review_doc": r.review_doc,
                "review_churn_lines": r.review_churn_lines,
                "review_churn_pct": r.review_churn_pct,
                "review_due": r.review_due,
                "status": r.status,
            })
        })
        .collect();
    let pairs: Vec<JsonValue> = report
        .top_clone_pairs
        .iter()
        .map(|(a, b, c)| json!({"file_a": a, "file_b": b, "shared_shingles": c}))
        .collect();
    let review_candidates: Vec<&str> = report
        .subsystems
        .iter()
        .filter(|r| r.review_due)
        .map(|r| r.slug)
        .collect();
    let payload = json!({
        "review_churn_threshold_pct": report.review_churn_threshold_pct,
        "churn_since_override": report.churn_since_override,
        "review_candidates": review_candidates,
        "subsystems": subs,
        "top_clone_pairs": pairs,
        "totals": {
            "files": report.subsystems.iter().map(|r| r.files).sum::<usize>(),
            "prod_loc": report.subsystems.iter().map(|r| r.prod_loc).sum::<usize>(),
            "big_files": report.subsystems.iter().map(|r| r.big_files).sum::<usize>(),
            "fns": report.subsystems.iter().map(|r| r.fns).sum::<usize>(),
            "fns_gt_100": report.subsystems.iter().map(|r| r.fns_gt_100).sum::<usize>(),
            "fns_high_cog": report.subsystems.iter().map(|r| r.fns_high_cog).sum::<usize>(),
            "panics": report.subsystems.iter().map(|r| r.panics).sum::<usize>(),
            "unsafe": report.subsystems.iter().map(|r| r.unsafe_cnt).sum::<usize>(),
            "disallowed_allows": report.subsystems.iter().map(|r| r.disallowed_allows).sum::<usize>(),
            "direct_vfs_handles": report.subsystems.iter().map(|r| r.direct_vfs_handles).sum::<usize>(),
            "mem_bounded": report.subsystems.iter().map(|r| r.mem_bounded).sum::<usize>(),
            "oracle_gaps": report.subsystems.iter().map(|r| r.oracle_gaps).sum::<usize>(),
            "prep_findings": report.subsystems.iter().map(|r| r.prep_findings).sum::<usize>(),
        },
    });
    serde_json::to_string_pretty(&payload).map_err(|e| format!("json serialize: {e}"))
}

fn parse_baseline_usize(
    obj: &serde_json::Map<String, JsonValue>,
    slug: &str,
    field: &str,
) -> Result<usize, String> {
    let raw = obj
        .get(field)
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| format!("{BASELINE_REL_PATH}: `{slug}` missing integer `{field}`"))?;
    usize::try_from(raw).map_err(|_| format!("{BASELINE_REL_PATH}: `{slug}` `{field}` overflow"))
}

fn parse_baseline_score(
    obj: &serde_json::Map<String, JsonValue>,
    slug: &str,
    field: &str,
    min: f64,
    max: f64,
) -> Result<f64, String> {
    let val = obj
        .get(field)
        .and_then(JsonValue::as_f64)
        .ok_or_else(|| format!("{BASELINE_REL_PATH}: `{slug}` missing numeric `{field}`"))?;
    if !val.is_finite() || val < min || val > max {
        return Err(format!(
            "{BASELINE_REL_PATH}: `{slug}` `{field}` ({val}) must be in {min:.1}..={max:.1}"
        ));
    }
    Ok(val)
}

fn parse_baseline_str(
    obj: &serde_json::Map<String, JsonValue>,
    slug: &str,
    field: &str,
) -> Result<String, String> {
    let s = obj
        .get(field)
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!("{BASELINE_REL_PATH}: `{slug}` missing non-empty string `{field}`")
        })?;
    Ok(s.to_owned())
}

fn is_iso_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
}

fn parse_baseline(raw: &str) -> Result<BaselineFile, String> {
    let parsed: JsonValue =
        serde_json::from_str(raw).map_err(|e| format!("parse {BASELINE_REL_PATH}: {e}"))?;
    let det_struct_tolerance = parsed
        .get("det_struct_tolerance")
        .and_then(JsonValue::as_f64)
        .unwrap_or(DET_STRUCT_TOLERANCE);
    if !det_struct_tolerance.is_finite() || det_struct_tolerance < 0.0 {
        return Err(format!(
            "{BASELINE_REL_PATH}: invalid `det_struct_tolerance` ({det_struct_tolerance})"
        ));
    }
    let review_churn_threshold_pct = parsed
        .get("review_churn_threshold_pct")
        .and_then(JsonValue::as_f64)
        .unwrap_or(DEFAULT_REVIEW_CHURN_THRESHOLD_PCT);
    if !review_churn_threshold_pct.is_finite()
        || review_churn_threshold_pct <= 0.0
        || review_churn_threshold_pct > 100.0
    {
        return Err(format!(
            "{BASELINE_REL_PATH}: `review_churn_threshold_pct` ({review_churn_threshold_pct}) must be in (0, 100]"
        ));
    }
    let subs = parsed
        .get("subsystems")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| format!("{BASELINE_REL_PATH}: missing \"subsystems\" object"))?;
    let mut out = BTreeMap::new();
    for (slug, val) in subs {
        let obj = val
            .as_object()
            .ok_or_else(|| format!("{BASELINE_REL_PATH}: subsystem `{slug}` must be an object"))?;
        let det_struct = parse_baseline_score(obj, slug, "det_struct", 0.0, 10.0)?;
        let big_files = parse_baseline_usize(obj, slug, "big_files")?;
        let direct_vfs_handles = parse_baseline_usize(obj, slug, "direct_vfs_handles")?;
        let mem_bounded = parse_baseline_usize(obj, slug, "mem_bounded")?;
        let soundness = parse_baseline_score(obj, slug, "soundness", 1.0, 10.0)?;
        let design = parse_baseline_score(obj, slug, "design", 1.0, 10.0)?;
        let reviewed_date = parse_baseline_str(obj, slug, "reviewed_date")?;
        if !is_iso_date(&reviewed_date) {
            return Err(format!(
                "{BASELINE_REL_PATH}: `{slug}` `reviewed_date` ({reviewed_date:?}) must be YYYY-MM-DD"
            ));
        }
        let reviewed_commit = parse_baseline_str(obj, slug, "reviewed_commit")?;
        if !(7..=40).contains(&reviewed_commit.len())
            || !reviewed_commit.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(format!(
                "{BASELINE_REL_PATH}: `{slug}` `reviewed_commit` ({reviewed_commit:?}) must be 7-40 hex chars"
            ));
        }
        let review_doc = parse_baseline_str(obj, slug, "review_doc")?;
        out.insert(
            slug.clone(),
            BaselineEntry {
                det_struct,
                big_files,
                direct_vfs_handles,
                mem_bounded,
                soundness,
                design,
                reviewed_date,
                reviewed_commit,
                review_doc,
            },
        );
    }
    Ok(BaselineFile {
        det_struct_tolerance,
        review_churn_threshold_pct,
        subsystems: out,
    })
}

fn format_baseline(report: &FullReport, existing: &BaselineFile) -> Result<String, String> {
    let mut subs = serde_json::Map::new();
    for r in &report.subsystems {
        let prev = existing.subsystems.get(r.slug).ok_or_else(|| {
            format!(
                "{BASELINE_REL_PATH}: missing review metadata for `{}` — seed soundness/design/reviewed_date/reviewed_commit/review_doc before running --update-baseline",
                r.slug
            )
        })?;
        subs.insert(
            r.slug.to_owned(),
            json!({
                "big_files": r.big_files,
                "design": prev.design,
                "det_struct": r.det_struct,
                "direct_vfs_handles": r.direct_vfs_handles,
                "mem_bounded": r.mem_bounded,
                "review_doc": prev.review_doc,
                "reviewed_commit": prev.reviewed_commit,
                "reviewed_date": prev.reviewed_date,
                "soundness": prev.soundness,
            }),
        );
    }
    let payload = json!({
        "det_struct_tolerance": existing.det_struct_tolerance,
        "review_churn_threshold_pct": existing.review_churn_threshold_pct,
        "subsystems": subs,
    });
    let mut s = serde_json::to_string_pretty(&payload)
        .map_err(|e| format!("baseline json serialize: {e}"))?;
    s.push('\n');
    Ok(s)
}

fn evaluate_ratchet(
    report: &FullReport,
    baseline: &BaselineFile,
    root: Option<&Path>,
) -> Result<(), String> {
    let mut violations = Vec::new();
    let mut seen = HashSet::new();
    let tol = baseline.det_struct_tolerance;
    for r in &report.subsystems {
        seen.insert(r.slug);
        let Some(base) = baseline.subsystems.get(r.slug) else {
            violations.push(format!("- `{}` missing from {BASELINE_REL_PATH}", r.slug));
            continue;
        };
        if let Some(root) = root
            && !root.join(&base.review_doc).is_file()
        {
            violations.push(format!(
                "- `{}` review_doc `{}` does not exist",
                r.slug, base.review_doc
            ));
        }
        if r.det_struct + tol + 1e-9 < base.det_struct {
            violations.push(format!(
                "- `{}` Det-Struct regressed: {:.1} < {:.1} (baseline {:.1}, max drop {:.1})",
                r.slug,
                r.det_struct,
                base.det_struct - tol,
                base.det_struct,
                tol,
            ));
        }
        if r.big_files > base.big_files {
            violations.push(format!(
                "- `{}` files >{} LOC grew: {} -> {} (largest: `{}` at {} LOC)",
                r.slug,
                BIG_FILE_THRESHOLD,
                base.big_files,
                r.big_files,
                r.max_file_rel,
                r.max_file_loc,
            ));
        }
        if r.direct_vfs_handles > base.direct_vfs_handles {
            violations.push(format!(
                "- `{}` direct VFS handles grew: {} -> {} (route reads through FilePool instead of vfs.open_read())",
                r.slug, base.direct_vfs_handles, r.direct_vfs_handles,
            ));
        }
        if r.mem_bounded > base.mem_bounded {
            violations.push(format!(
                "- `{}` `// mem-bounded:` markers grew: {} -> {} (use Tracked*/Accounting* or explicit clamps instead of escape-hatch comments)",
                r.slug, base.mem_bounded, r.mem_bounded,
            ));
        }
    }
    for slug in baseline.subsystems.keys() {
        if !seen.contains(slug.as_str()) {
            violations.push(format!(
                "- `{slug}` in {BASELINE_REL_PATH} does not match any subsystem"
            ));
        }
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "structural health ratchet failed against {BASELINE_REL_PATH}:\n{}\nsplit/simplify the regression or run `cargo xtask health --update-baseline` with justification",
            violations.join("\n")
        ))
    }
}

/// Fast coverage-only gate: verifies 100% core production file assignment and valid oracle paths.
pub(crate) fn check_coverage(root: &Path) -> Result<String, String> {
    let prod_files = collect_prod_files(root)?;
    let mut gaps = 0usize;
    for sub in SUBSYSTEMS {
        let oracles = evaluate_oracles(root, sub)?;
        gaps += oracles.iter().filter(|&&v| v == ".").count();
    }
    Ok(format!(
        "health: ok ({} subsystems, {} core prod files, 0 unassigned, all oracle paths verified, {} open oracle gap(s))\n",
        SUBSYSTEMS.len(),
        prod_files.len(),
        gaps,
    ))
}

/// Full push gate: verifies 100% core file coverage, oracle paths, review metadata, and no
/// structural regression against [`BASELINE_REL_PATH`].
pub(crate) fn check_all(root: &Path) -> Result<String, String> {
    let report = build_report(root, None, false)?;
    let baseline_path = root.join(BASELINE_REL_PATH);
    let raw = std::fs::read_to_string(&baseline_path).map_err(|e| {
        format!(
            "read {}: {e} (run `cargo xtask health --update-baseline` to generate it)",
            baseline_path.display()
        )
    })?;
    let baseline = parse_baseline(&raw)?;
    evaluate_ratchet(&report, &baseline, Some(root))?;
    let doc_path = root.join(HEALTH_DOC_REL_PATH);
    let doc_raw = std::fs::read_to_string(&doc_path)
        .map_err(|e| format!("read {}: {e}", doc_path.display()))?;
    if !doc_raw.contains(HEALTH_DOC_BEGIN_MARKER) || !doc_raw.contains(HEALTH_DOC_END_MARKER) {
        return Err(format!(
            "{HEALTH_DOC_REL_PATH} must contain `{HEALTH_DOC_BEGIN_MARKER}` and `{HEALTH_DOC_END_MARKER}`"
        ));
    }
    let files: usize = report.subsystems.iter().map(|r| r.files).sum();
    let gaps: usize = report.subsystems.iter().map(|r| r.oracle_gaps).sum();
    Ok(format!(
        "health: ok ({} subsystems, {} core prod files, 0 unassigned, all oracle paths verified, {} open oracle gap(s), ratchet & review anchors ok vs {BASELINE_REL_PATH})\n",
        report.subsystems.len(),
        files,
        gaps,
    ))
}

pub(crate) fn update_baseline(root: &Path) -> Result<String, String> {
    let baseline_path = root.join(BASELINE_REL_PATH);
    let existing_raw = std::fs::read_to_string(&baseline_path)
        .map_err(|e| format!("read {}: {e}", baseline_path.display()))?;
    let existing = parse_baseline(&existing_raw)?;
    let report = build_report(root, None, false)?;
    let encoded = format_baseline(&report, &existing)?;
    std::fs::write(&baseline_path, encoded)
        .map_err(|e| format!("write {}: {e}", baseline_path.display()))?;

    let doc_path = root.join(HEALTH_DOC_REL_PATH);
    let doc_synced = if doc_path.is_file() {
        let doc_raw = std::fs::read_to_string(&doc_path)
            .map_err(|e| format!("read {}: {e}", doc_path.display()))?;
        let generated = format_health_doc_section(&report);
        let updated = replace_generated_section(&doc_raw, &generated)?;
        std::fs::write(&doc_path, updated)
            .map_err(|e| format!("write {}: {e}", doc_path.display()))?;
        true
    } else {
        false
    };

    if doc_synced {
        Ok(format!(
            "health: updated {BASELINE_REL_PATH} and synced {HEALTH_DOC_REL_PATH} ({} subsystems)\n",
            report.subsystems.len()
        ))
    } else {
        Ok(format!(
            "health: updated {BASELINE_REL_PATH} ({} subsystems)\n",
            report.subsystems.len()
        ))
    }
}

pub(crate) fn run(root: &Path, mode: HealthMode) -> Result<String, String> {
    match mode {
        HealthMode::Check => check_all(root),
        HealthMode::CheckCoverage => check_coverage(root),
        HealthMode::UpdateBaseline => update_baseline(root),
        HealthMode::Markdown { since } => {
            let report = build_report(root, since.as_deref(), true)?;
            format_markdown(&report, None)
        }
        HealthMode::Json { since } => {
            let report = build_report(root, since.as_deref(), true)?;
            let mut s = format_json(&report)?;
            s.push('\n');
            Ok(s)
        }
        HealthMode::Subsystem(slug) => {
            let report = build_report(root, None, true)?;
            format_markdown(&report, Some(&slug))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn ast_filters_test_mods_and_standalone_test_fns_and_counts_vfs_fields_accurately() {
        let src = r##"
use std::collections::HashMap;
use rizzdb_log::VfsReadFile;

trait Tr {
    fn sig_only(&self, f: &dyn VfsReadFile) -> usize;
}

struct Holder {
    file: Box<dyn VfsReadFile>,
}

/// Doc comments mentioning `.unwrap()` or `panic!()` must be ignored.
pub fn prod_fn<'a>(s: &'a str, vfs: &Vfs) -> usize {
    let raw = r#"panic!("not real") .unwrap()"#;
    let ch = 'a';
    let _ = (s, raw, ch);
    /* nested /* comment .expect("ignored") */ still comment */
    let _f = vfs.open_read("x");
    let x = Some(1).unwrap();
    #[allow(clippy::disallowed_methods)]
    let y = x + 1;
    y
}

#[cfg(not(test))]
mod prod_mod {
    pub fn kept() {
        panic!("real prod panic");
    }
}

#[cfg(any(test, feature = "bench"))]
fn bench_or_test_kept() {}

#[cfg(all(test, not(loom)))]
fn non_loom_test_only() {
    panic!("excluded");
}

#[cfg(test)]
fn standalone_test_helper() {
    Some(1).unwrap();
    panic!("standalone test panic");
}

#[cfg(test)]
mod tests {
    #[test]
    fn ignored_in_prod() {
        Some(1).unwrap();
        panic!("test panic");
    }
}
"##;
        let fm = analyze_source("crates/rizzdb-core/src/sample.rs", "core", src).unwrap();
        assert_eq!(fm.panics, 2, "only prod unwrap + cfg(not(test)) panic");
        assert_eq!(fm.disallowed_allows, 1);
        assert_eq!(fm.unsafe_cnt, 0);
        // Only the struct field `file: Box<dyn VfsReadFile>` and `vfs.open_read(...)` count;
        // `use rizzdb_log::VfsReadFile` and the trait parameter `&dyn VfsReadFile` do not.
        assert_eq!(fm.direct_vfs_handles, 2);
        let names: Vec<&str> = fm.fns.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, vec!["prod_fn", "kept", "bench_or_test_kept"]);
    }

    #[test]
    fn cognitive_complexity_distinguishes_flat_match_from_nested_spaghetti() {
        let src = r#"
pub fn flat_match(x: u8) -> u8 {
    match x {
        0 => 1,
        1 => 2,
        2 => 3,
        3 => 4,
        _ => 5,
    }
}

pub fn else_if_chain(a: bool, b: bool, c: bool) -> u8 {
    if a && b && c {
        1
    } else if a && b || c {
        2
    } else {
        3
    }
}

pub fn nested_spaghetti(xs: &[i32]) -> i32 {
    let mut sum = 0;
    for &x in xs {
        if x > 0 {
            match x {
                1 => {
                    while sum < 10 {
                        sum += 1;
                    }
                }
                _ => sum += x,
            }
        }
    }
    sum
}

pub fn let_else_branch(opt: Option<i32>) -> i32 {
    let Some(v) = opt else {
        return 0;
    };
    v
}
"#;
        let fm = analyze_source("crates/rizzdb-core/src/cog.rs", "core", src).unwrap();
        let by_name: HashMap<&str, &FnMetrics> =
            fm.fns.iter().map(|f| (f.name.as_str(), f)).collect();
        // Flat match = 1 (not 5!)
        assert_eq!(by_name["flat_match"].cog_complexity, 1);
        assert_eq!(by_name["flat_match"].max_ctrl_depth, 1);
        // `if` (+1) + `a && b && c` (+1) + `else if` (+1) + `a && b || c` (+2) + `else` (+1) = 6
        assert_eq!(by_name["else_if_chain"].cog_complexity, 6);
        assert_eq!(by_name["else_if_chain"].max_ctrl_depth, 1);
        // `for` (+1, nest 0) -> `if` (+2, nest 1) -> `match` (+3, nest 2) -> `while` (+4, nest 3) = 10
        assert_eq!(by_name["nested_spaghetti"].cog_complexity, 10);
        assert_eq!(by_name["nested_spaghetti"].max_ctrl_depth, 4);
        assert_eq!(by_name["let_else_branch"].cog_complexity, 1);
        assert_eq!(by_name["let_else_branch"].max_ctrl_depth, 1);
    }

    #[test]
    fn clone_detector_separates_intra_cross_and_strips_use_imports() {
        let body = r#"
pub fn step_alpha(a: usize, b: usize, c: usize) -> usize {
    let mut acc = 0;
    for i in 0..a {
        if i % 2 == 0 {
            acc += b + i;
        } else {
            acc += c + i;
        }
    }
    acc
}
"#;
        let a = format!("use std::collections::BTreeMap;\n{body}");
        let b = format!(
            "use std::collections::HashMap;\n{}",
            body.replace("step_alpha", "step_beta")
        );
        let c = "pub fn unique_tiny(x: i32) -> i32 { x + 1 }\n";

        let files = vec![
            analyze_source("crates/rizzdb-txn/src/bitmap_segments.rs", "seg-orch", &a).unwrap(),
            analyze_source("crates/rizzdb-txn/src/fts.rs", "seg-orch", &b).unwrap(),
            analyze_source("crates/rizzdb-exec/src/subquery.rs", "exec-subq", &b).unwrap(),
            analyze_source("crates/rizzdb-sync/src/cell.rs", "sync", c).unwrap(),
        ];
        let (dups, top_pairs) = compute_clones(&files, 15);
        let (seg_intra, seg_cross) = dups["seg-orch"];
        let (subq_intra, subq_cross) = dups["exec-subq"];
        let (sync_intra, sync_cross) = dups["sync"];

        assert!(seg_intra > 80.0, "seg_intra={seg_intra}");
        assert!(seg_cross > 80.0, "seg_cross={seg_cross}");
        assert_eq!(subq_intra, 0.0);
        assert!(subq_cross > 80.0, "subq_cross={subq_cross}");
        assert_eq!((sync_intra, sync_cross), (0.0, 0.0));
        assert!(!top_pairs.is_empty());
    }

    #[test]
    fn det_struct_score_is_monotonic_and_bounded() {
        let clean = compute_det_struct_score(1500, 0.0, 600, 80, 40, 8, 0, 0.0, 0.0, 0, 0);
        let messy = compute_det_struct_score(12000, 0.85, 3500, 200, 160, 45, 30, 35.0, 5.0, 30, 3);
        assert_eq!(clean, 10.0);
        assert!(messy < 4.0, "messy={messy}");
        assert!(messy >= 0.0);
    }

    fn sample_report(
        slug: &'static str,
        det_struct: f64,
        big_files: usize,
        direct_vfs_handles: usize,
        mem_bounded: usize,
    ) -> FullReport {
        FullReport {
            subsystems: vec![SubsystemReport {
                slug,
                title: slug,
                files: 4,
                prod_loc: 2_000,
                big_files,
                max_file_loc: 1_600,
                max_file_rel: format!("crates/{slug}/src/big.rs"),
                fns: 20,
                p95_fn_loc: 50,
                fns_gt_100: 0,
                p95_cog: 10,
                fns_high_cog: 0,
                max_ctrl_depth: 2,
                dup_intra_pct: 0.0,
                dup_cross_pct: 0.0,
                panics: 0,
                unsafe_cnt: 0,
                disallowed_allows: 0,
                direct_vfs_handles,
                mem_bounded,
                oracles: ["-"; 7],
                oracle_gaps: 0,
                det_struct,
                prep_findings: 0,
                soundness: Some(7.0),
                design: Some(7.5),
                reviewed_date: Some("2026-12-28".to_owned()),
                reviewed_commit: Some("2cd1fc2".to_owned()),
                review_doc: Some("docs/records/reviews/2026-12-28-blind-reaudit.md".to_owned()),
                review_churn_lines: None,
                review_churn_pct: None,
                review_due: false,
                status: "Healthy",
                top_files: Vec::new(),
                top_fns_loc: Vec::new(),
                top_fns_cog: Vec::new(),
            }],
            top_clone_pairs: Vec::new(),
            review_churn_threshold_pct: DEFAULT_REVIEW_CHURN_THRESHOLD_PCT,
            churn_since_override: None,
        }
    }

    fn sample_existing_baseline(slug: &str) -> BaselineFile {
        let mut subsystems = BTreeMap::new();
        subsystems.insert(
            slug.to_owned(),
            BaselineEntry {
                det_struct: 6.2,
                big_files: 1,
                direct_vfs_handles: 3,
                mem_bounded: 5,
                soundness: 7.0,
                design: 7.5,
                reviewed_date: "2026-12-28".to_owned(),
                reviewed_commit: "2cd1fc2".to_owned(),
                review_doc: "docs/records/reviews/2026-12-28-blind-reaudit.md".to_owned(),
            },
        );
        BaselineFile {
            det_struct_tolerance: DET_STRUCT_TOLERANCE,
            review_churn_threshold_pct: DEFAULT_REVIEW_CHURN_THRESHOLD_PCT,
            subsystems,
        }
    }

    #[test]
    fn ratchet_allows_improvements_and_tolerance_and_rejects_regressions() {
        let base_report = sample_report("seg-orch", 6.2, 1, 3, 5);
        let existing = sample_existing_baseline("seg-orch");
        let raw = format_baseline(&base_report, &existing).unwrap();
        let baseline = parse_baseline(&raw).unwrap();
        assert_eq!(
            baseline.subsystems["seg-orch"],
            BaselineEntry {
                det_struct: 6.2,
                big_files: 1,
                direct_vfs_handles: 3,
                mem_bounded: 5,
                soundness: 7.0,
                design: 7.5,
                reviewed_date: "2026-12-28".to_owned(),
                reviewed_commit: "2cd1fc2".to_owned(),
                review_doc: "docs/records/reviews/2026-12-28-blind-reaudit.md".to_owned(),
            }
        );

        let rendered = format_health_doc_section(&base_report);
        assert!(
            rendered.contains(
                "[2026-12-28 (`2cd1fc2`)](../records/reviews/2026-12-28-blind-reaudit.md)"
            ),
            "rendered={rendered}"
        );

        // Improvement and exact -0.2 tolerance boundary pass.
        evaluate_ratchet(&sample_report("seg-orch", 6.8, 0, 2, 4), &baseline, None).unwrap();
        evaluate_ratchet(&sample_report("seg-orch", 6.0, 1, 3, 5), &baseline, None).unwrap();

        // Drop beyond tolerance (>0.2) fails.
        let err = evaluate_ratchet(&sample_report("seg-orch", 5.9, 1, 3, 5), &baseline, None)
            .unwrap_err();
        assert!(err.contains("Det-Struct regressed"), "err={err}");

        // Any new >1.5k LOC file fails even when Det-Struct is within tolerance.
        let err = evaluate_ratchet(&sample_report("seg-orch", 6.1, 2, 3, 5), &baseline, None)
            .unwrap_err();
        assert!(err.contains("files >1500 LOC grew: 1 -> 2"), "err={err}");

        // Any growth in direct VFS handles fails.
        let err = evaluate_ratchet(&sample_report("seg-orch", 6.2, 1, 4, 5), &baseline, None)
            .unwrap_err();
        assert!(err.contains("direct VFS handles grew: 3 -> 4"), "err={err}");

        // Any growth in `// mem-bounded:` markers fails.
        let err = evaluate_ratchet(&sample_report("seg-orch", 6.2, 1, 3, 6), &baseline, None)
            .unwrap_err();
        assert!(
            err.contains("`// mem-bounded:` markers grew: 5 -> 6"),
            "err={err}"
        );

        // Missing or stale subsystem slug fails.
        let err =
            evaluate_ratchet(&sample_report("sql", 6.2, 1, 0, 0), &baseline, None).unwrap_err();
        assert!(err.contains("missing from"), "err={err}");
        assert!(err.contains("does not match any subsystem"), "err={err}");
    }

    #[test]
    fn parse_baseline_rejects_invalid_review_metadata() {
        let bad_commit = r#"{
          "det_struct_tolerance": 0.2,
          "review_churn_threshold_pct": 25.0,
          "subsystems": {
            "core": {
              "big_files": 0, "det_struct": 7.0, "direct_vfs_handles": 0, "mem_bounded": 0,
              "soundness": 7.0, "design": 7.0, "reviewed_date": "2026-12-26",
              "reviewed_commit": "not-hex!",
              "review_doc": "docs/records/reviews/2026-12-26-bars-reaudit.md"
            }
          }
        }"#;
        let err = parse_baseline(bad_commit).unwrap_err();
        assert!(err.contains("reviewed_commit"), "err={err}");

        let bad_date = bad_commit
            .replace("not-hex!", "7f7b426")
            .replace("2026-12-26", "12/26/2026");
        let err = parse_baseline(&bad_date).unwrap_err();
        assert!(err.contains("reviewed_date"), "err={err}");

        let bad_score = bad_commit
            .replace("not-hex!", "7f7b426")
            .replace("\"soundness\": 7.0", "\"soundness\": 11.0");
        let err = parse_baseline(&bad_score).unwrap_err();
        assert!(err.contains("soundness"), "err={err}");
    }

    #[test]
    fn parse_git_numstat_z_handles_edits_renames_and_non_prod_exclusions() {
        let mut raw = Vec::new();
        // Normal edit in core: max(120, 40) = 120
        raw.extend_from_slice(b"120\t40\tcrates/rizzdb-core/src/hash.rs\0");
        // Pure rename in sql with 0 edits: 0 churn
        raw.extend_from_slice(
            b"0\t0\t\0crates/rizzdb-sql/src/old.rs\0crates/rizzdb-sql/src/new.rs\0",
        );
        // Rename with edits in exec-subq: max(30, 50) = 50
        raw.extend_from_slice(
            b"30\t50\t\0crates/rizzdb-exec/src/window/a.rs\0crates/rizzdb-exec/src/window/b.rs\0",
        );
        // Test-only file and non-core crate must be ignored.
        raw.extend_from_slice(b"500\t10\tcrates/rizzdb-core/tests/fast.rs\0");
        raw.extend_from_slice(b"400\t0\tcrates/rizzdb-bench/src/sim.rs\0");
        raw.extend_from_slice(b"80\t0\tcrates/rizzdb-txn/src/seg_store/shuttle_tests.rs\0");
        // Binary entry must be skipped cleanly.
        raw.extend_from_slice(b"-\t-\tcrates/rizzdb-core/src/data.bin\0");

        let test_set = HashSet::new();
        let churn = parse_git_numstat_z(&raw, &test_set);
        assert_eq!(churn.get("core"), Some(&120));
        assert_eq!(churn.get("exec-subq"), Some(&50));
        assert!(!churn.contains_key("sql"));
        assert!(!churn.contains_key("seg-orch"));
    }

    #[test]
    fn derive_status_covers_all_operational_states() {
        assert_eq!(derive_status(Some(5.5), Some(5.0), 6.0, 0), "Rewrite");
        assert_eq!(derive_status(Some(5.5), Some(6.0), 6.0, 0), "Harden");
        assert_eq!(derive_status(Some(6.9), Some(8.0), 8.0, 0), "Harden");
        assert_eq!(derive_status(Some(7.0), Some(6.8), 7.5, 0), "Prep on touch");
        assert_eq!(derive_status(Some(7.0), Some(7.5), 5.4, 0), "Prep on touch");
        assert_eq!(derive_status(Some(7.0), Some(7.5), 7.5, 1), "Prep on touch");
        assert_eq!(derive_status(Some(7.0), Some(7.0), 5.5, 0), "Healthy");
    }

    #[test]
    fn parse_prep_findings_counts_only_prep_on_touch_section() {
        let doc = r#"# Code & Architectural Findings

## Open

- 2026-12-28 [core] (IS-1234): open item should not be counted in prep.

## Prep on touch

- 2026-12-27 [storage] (IS-9mcv): first storage note
  with wrapped continuation line [ignored]
- 2026-12-28 [exec-core] (IS-cr66): first exec-core note
- 2026-12-28 [exec-core] (MS-0050): second exec-core note
"#;
        let counts = parse_prep_findings(doc);
        assert_eq!(counts.get("core"), None);
        assert_eq!(counts.get("storage"), Some(&1));
        assert_eq!(counts.get("exec-core"), Some(&2));
    }

    #[test]
    fn replace_generated_section_swaps_marker_body_and_rejects_missing_markers() {
        let doc = format!(
            "# Header\n{HEALTH_DOC_BEGIN_MARKER}\nold body\n{HEALTH_DOC_END_MARKER}\n## Footer\n"
        );
        let updated = replace_generated_section(&doc, "new table\n").unwrap();
        assert!(updated.contains("# Header\n"));
        assert!(updated.contains("new table\n"));
        assert!(!updated.contains("old body"));
        assert!(updated.contains("## Footer\n"));

        assert!(replace_generated_section("# Missing markers", "x").is_err());
    }

    #[test]
    fn mem_bounded_count_ignores_test_cfg_sections() {
        let src = r#"
struct Prod {
    // mem-bounded: fixed schema width
    cols: Vec<u8>,
}

#[cfg(test)]
mod tests {
    struct TestOnly {
        // mem-bounded: ignored inside cfg(test)
        items: Vec<u8>,
    }
}
"#;
        let fm = analyze_source("crates/rizzdb-core/src/sample.rs", "core", src).unwrap();
        assert_eq!(fm.mem_bounded, 1);
    }

    #[test]
    fn live_repo_has_full_coverage_valid_oracles_and_baseline_entries() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let msg = check_coverage(&root).unwrap();
        assert!(msg.contains("0 unassigned"), "msg={msg}");
        let raw = std::fs::read_to_string(root.join(BASELINE_REL_PATH)).unwrap();
        let baseline = parse_baseline(&raw).unwrap();
        assert_eq!(baseline.subsystems.len(), SUBSYSTEMS.len());
        for sub in SUBSYSTEMS {
            let entry = baseline
                .subsystems
                .get(sub.slug)
                .unwrap_or_else(|| panic!("baseline missing {}", sub.slug));
            assert!(
                root.join(&entry.review_doc).is_file(),
                "missing review_doc {}",
                entry.review_doc
            );
        }
    }

    #[test]
    fn exec_subq_classifies_window_and_subquery_dirs_by_prefix() {
        assert_eq!(
            classify_subsystem("crates/rizzdb-exec/src/window/spilled.rs"),
            Some("exec-subq")
        );
        assert_eq!(
            classify_subsystem("crates/rizzdb-exec/src/window/spilled_frames.rs"),
            Some("exec-subq")
        );
        assert_eq!(
            classify_subsystem("crates/rizzdb-exec/src/subquery/future_helper.rs"),
            Some("exec-subq")
        );
        assert_eq!(
            classify_subsystem("crates/rizzdb-exec/src/join/hash.rs"),
            Some("exec-core")
        );
    }
}
