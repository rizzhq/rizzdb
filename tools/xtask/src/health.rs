//! `cargo xtask health`: deterministic subsystem structural health & oracle telemetry.
//!
//! Partitions every tracked production Rust file across the 12 core crates (excluding
//! `experimental/`, `rizzdb-bench`, and `rizzdb-demo-shop`) into 13 disjoint subsystems,
//! strips inline `#[cfg(test|loom|shuttle)]` modules via [`crate::count::test_modules`],
//! and reports modularity, 60-token normalized DRY clone rates, static panic/FD hygiene,
//! a file-verified 7-column oracle matrix, and the scale-invariant `Det-Struct` index.
//!
//! See `docs/readiness-rubric.md` for the BARS 1–10 rubric paired with this telemetry.

use crate::count::{SUPPORT_FILES, test_files, test_modules, tracked_rust_files};
use crate::tokens::{Kind, Tok, lex};
use serde_json::{Value as JsonValue, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;

const CORE_CRATES: &[&str] = &[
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
    "crates/rizzdb-txn/src/bitmap_segments.rs",
    "crates/rizzdb-txn/src/json_bitmap.rs",
    "crates/rizzdb-txn/src/fts.rs",
    "crates/rizzdb-txn/src/index.rs",
    "crates/rizzdb-txn/src/index/read.rs",
    "crates/rizzdb-txn/src/facets.rs",
    "crates/rizzdb-txn/src/recovery.rs",
    "crates/rizzdb-txn/src/verify.rs",
];

const EXEC_SUBQ_FILES: &[&str] = &[
    "crates/rizzdb-exec/src/subquery.rs",
    "crates/rizzdb-exec/src/window.rs",
    "crates/rizzdb-exec/src/decorrelate.rs",
];

const WIRE_COPY_FILES: &[&str] = &[
    "crates/rizzdb-server/src/wire.rs",
    "crates/rizzdb-server/src/scram.rs",
    "crates/rizzdb-server/src/copy.rs",
];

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

#[derive(Clone, Copy)]
enum OracleSpec {
    /// Not applicable to this subsystem (`-`).
    Na,
    /// Applicable to this subsystem, currently missing automated coverage (`.`).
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
            OracleSpec::Gap, // Blind spot: concurrent MemorySlot::set accounting
            OracleSpec::Evidence(&["crates/rizzdb-core/src/types.rs"]),
            OracleSpec::Evidence(&["scripts/verify-pg-compat.py"]),
            OracleSpec::Evidence(&["fuzz/fuzz_targets/pgwire_protocol.rs"]),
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
            OracleSpec::Gap, // Blind spot: ENOSPC crash test covers FTS only, not Bitmap/JsonBitmap
            OracleSpec::Gap, // Blind spot: no Shuttle/fault test for post-commit .seg build/close
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/fast/verify_scrub.rs"]),
            OracleSpec::Evidence(&["crates/rizzdb-txn/tests/fast/index_oracle.rs"]),
            OracleSpec::Evidence(&[
                "fuzz/fuzz_targets/jbm_decoder.rs",
                "fuzz/fuzz_targets/fts_decoder.rs",
            ]),
            OracleSpec::Gap, // Blind spot: .seg FD caps omitted from open_run_files.rs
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
            OracleSpec::Gap, // Blind spot: SQLancer/SQLsmith omit windows, recursive CTEs, CTE DAGs
            OracleSpec::Evidence(&["scripts/verify-pg-compat.py"]),
            OracleSpec::Gap, // Blind spot: structured fuzzer omits CTE DAGs & windows
            OracleSpec::Gap, // Blind spot: spill_oracle_harness omits Window/WithRecursive/Correlated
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
            OracleSpec::Gap, // Blind spot: max_rows > 0 streaming portals & embedded memory bounds
        ],
    },
];

pub(crate) enum HealthMode {
    Markdown,
    Json,
    Subsystem(String),
    CheckCoverage,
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
        "rizzdb-lsm" | "rizzdb-store" => "storage",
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
            if EXEC_SUBQ_FILES.contains(&rel) {
                "exec-subq"
            } else {
                "exec-core"
            }
        }
        "rizzdb-query" => "query",
        "rizzdb-server" => {
            if WIRE_COPY_FILES.contains(&rel) {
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
    let tracked = tracked_rust_files(root)?;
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

#[derive(Debug)]
struct FileMetrics {
    rel: String,
    subsystem: &'static str,
    prod_loc: usize,
    fn_locs: Vec<(String, usize, usize)>,
    max_nesting: usize,
    panics: usize,
    unsafe_cnt: usize,
    disallowed_allows: usize,
    direct_vfs_handles: usize,
    norm_tokens: Vec<String>,
}

fn is_code_line(line: &str) -> bool {
    let trimmed = line.trim_start_matches([' ', '\t']);
    !trimmed.is_empty() && !trimmed.starts_with("//")
}

/// Returns `true` if `toks[i..]` is a `#[doc = ...]` or `#![doc = ...]` attribute and returns
/// the index after its closing `]`.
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

fn analyze_source(rel: &str, subsystem: &'static str, text: &str) -> Result<FileMetrics, String> {
    let toks = lex(text)?;
    let mut test_ranges = Vec::new();
    test_modules(&toks, 0..toks.len(), &mut test_ranges);

    let in_test = |line: usize| {
        test_ranges
            .iter()
            .any(|&(first, last)| (first..=last).contains(&line))
    };

    // 1-based code-line bitmap (matches `count.rs::count_file` line-for-line).
    let mut code_line_flags = vec![false];
    let mut prod_loc = 0usize;
    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let is_code = is_code_line(line) && !in_test(line_no);
        code_line_flags.push(is_code);
        if is_code {
            prod_loc += 1;
        }
    }

    // Collect production tokens (excluding inline test modules and `#[doc = ...]`).
    let mut prod_toks: Vec<&Tok> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        if in_test(toks[i].line) {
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

    // Build matched-delimiter index map for `prod_toks`.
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

    let mut fn_locs = Vec::new();
    let mut max_nesting = 0usize;
    let mut cur_depth = 0usize;
    let mut panics = 0usize;
    let mut unsafe_cnt = 0usize;
    let mut disallowed_allows = 0usize;
    let mut direct_vfs_handles = 0usize;
    let count_vfs = subsystem != "log" && rel != "crates/rizzdb-lsm/src/files.rs";

    let n = prod_toks.len();
    for idx in 0..n {
        let tok = prod_toks[idx];
        match &tok.kind {
            Kind::Open('{', _) => {
                cur_depth += 1;
                if cur_depth > max_nesting {
                    max_nesting = cur_depth;
                }
            }
            Kind::Close('}') => cur_depth = cur_depth.saturating_sub(1),
            Kind::Punct('#') => {
                let bracket = if idx + 1 < n && prod_toks[idx + 1].is_punct('!') {
                    idx + 2
                } else {
                    idx + 1
                };
                if bracket < n
                    && prod_toks[bracket].opens('[').is_some()
                    && let Some(close) = close_of[bracket]
                    && bracket + 1 < close
                    && prod_toks[bracket + 1].is_ident("allow")
                {
                    let has_disallowed = prod_toks[bracket + 2..close].iter().any(|t| {
                        t.ident()
                            .is_some_and(|name| name.starts_with("disallowed_"))
                    });
                    if has_disallowed {
                        disallowed_allows += 1;
                    }
                }
            }
            Kind::Ident(ident) => {
                let s = ident.as_str();
                if s == "unsafe" {
                    unsafe_cnt += 1;
                } else if ((s == "unwrap" || s == "expect")
                    && idx > 0
                    && prod_toks[idx - 1].is_punct('.')
                    && idx + 1 < n
                    && prod_toks[idx + 1].opens('(').is_some())
                    || ((s == "panic" || s == "todo" || s == "unimplemented")
                        && idx + 1 < n
                        && prod_toks[idx + 1].is_punct('!'))
                {
                    panics += 1;
                } else if count_vfs
                    && (s == "VfsReadFile"
                        || (s == "open_read"
                            && idx > 0
                            && prod_toks[idx - 1].is_punct('.')
                            && idx + 1 < n
                            && prod_toks[idx + 1].opens('(').is_some()))
                {
                    direct_vfs_handles += 1;
                } else if s == "fn"
                    && idx + 1 < n
                    && let Some(fn_name) = prod_toks[idx + 1].ident()
                {
                    // Walk forward over generics/params/return type/where clause until body `{` or `;`.
                    let mut j = idx + 2;
                    let mut angle = 0usize;
                    let mut body_open = None;
                    while j < n {
                        let tj = prod_toks[j];
                        if let Some(close) = close_of[j] {
                            if tj.opens('{').is_some() && angle == 0 {
                                body_open = Some(j);
                                break;
                            }
                            j = close + 1;
                            continue;
                        }
                        if tj.is_punct('<') {
                            angle += 1;
                        } else if tj.is_punct('>') {
                            angle = angle.saturating_sub(1);
                        } else if tj.is_punct(';') && angle == 0 {
                            break;
                        }
                        j += 1;
                    }
                    if let Some(open_idx) = body_open
                        && let Some(close_idx) = close_of[open_idx]
                    {
                        let start_line = tok.line;
                        let end_line = prod_toks[close_idx].line.min(code_line_flags.len() - 1);
                        let lines = code_line_flags[start_line..=end_line]
                            .iter()
                            .filter(|&&b| b)
                            .count();
                        fn_locs.push((fn_name.to_owned(), start_line, lines));
                    }
                }
            }
            _ => {}
        }
    }

    // Build normalized token stream (excluding `use ...;` statements) for 60-token DRY shingling.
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

    Ok(FileMetrics {
        rel: rel.to_owned(),
        subsystem,
        prod_loc,
        fn_locs,
        max_nesting,
        panics,
        unsafe_cnt,
        disallowed_allows,
        direct_vfs_handles,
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
    fns_gt_100: usize,
    dup_intra_pct: f64,
    dup_cross_pct: f64,
    panics: usize,
    oracle_gaps: usize,
) -> f64 {
    let mut score = 10.0;
    // 1. File modularity
    score -= (2.0 * big_file_loc_share).min(2.0);
    if max_file_loc > 3000 {
        score -= 0.5;
    }
    // 2. Function size distribution
    score -= (0.02 * p95_fn_loc.saturating_sub(60) as f64).min(1.5);
    if fn_count > 0 && (fns_gt_100 as f64 / fn_count as f64) > 0.08 {
        score -= 0.5;
    }
    // 3. DRY-ness (60-token normalized clones; 3% baseline tolerance)
    let dup_eff = dup_intra_pct + 0.5 * dup_cross_pct;
    score -= (0.08 * (dup_eff - 3.0).max(0.0)).min(3.0);
    // 4. Static panic/unwrap surface density (per 10k prod LOC)
    let density = if prod_loc > 0 {
        10_000.0 * panics as f64 / prod_loc as f64
    } else {
        0.0
    };
    score -= (0.18 * (1.0 + density).log2()).min(1.0);
    // 5. Applicable oracle blind spots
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
    max_nesting: usize,
    dup_intra_pct: f64,
    dup_cross_pct: f64,
    panics: usize,
    unsafe_cnt: usize,
    disallowed_allows: usize,
    direct_vfs_handles: usize,
    oracles: [&'static str; 7],
    oracle_gaps: usize,
    det_struct: f64,
    top_files: Vec<(String, usize, usize)>,
    top_fns: Vec<(String, String, usize, usize)>,
}

struct FullReport {
    subsystems: Vec<SubsystemReport>,
    top_clone_pairs: Vec<(String, String, usize)>,
}

fn build_report(root: &Path) -> Result<FullReport, String> {
    let prod_files = collect_prod_files(root)?;
    let mut metrics = Vec::with_capacity(prod_files.len());
    for (rel, sub) in &prod_files {
        let text = std::fs::read_to_string(root.join(rel))
            .map_err(|e| format!("cannot read {rel}: {e}"))?;
        let fm = analyze_source(rel, sub, &text).map_err(|e| format!("{rel}: {e}"))?;
        metrics.push(fm);
    }
    let (dup_pcts, top_clone_pairs) = compute_clones(&metrics, SHINGLE_LEN);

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
        let mut all_fns: Vec<(String, String, usize, usize)> = Vec::new();
        for f in fms {
            for (name, line, loc) in &f.fn_locs {
                all_fns.push((f.rel.clone(), name.clone(), *line, *loc));
            }
        }
        let fn_lengths: Vec<usize> = all_fns.iter().map(|(_, _, _, loc)| *loc).collect();
        let p95_fn_loc = percentile(fn_lengths, 95.0);
        let fns_gt_100 = all_fns
            .iter()
            .filter(|(_, _, _, loc)| *loc > LONG_FN_THRESHOLD)
            .count();
        let max_nesting = fms.iter().map(|f| f.max_nesting).max().unwrap_or(0);
        let panics: usize = fms.iter().map(|f| f.panics).sum();
        let unsafe_cnt: usize = fms.iter().map(|f| f.unsafe_cnt).sum();
        let disallowed_allows: usize = fms.iter().map(|f| f.disallowed_allows).sum();
        let direct_vfs_handles: usize = fms.iter().map(|f| f.direct_vfs_handles).sum();
        let (dup_intra, dup_cross) = dup_pcts.get(sub.slug).copied().unwrap_or((0.0, 0.0));
        let oracles = evaluate_oracles(root, sub)?;
        let oracle_gaps = oracles.iter().filter(|&&v| v == ".").count();

        let det_struct = compute_det_struct_score(
            prod_loc,
            big_file_loc_share,
            max_fm.map_or(0, |f| f.prod_loc),
            all_fns.len(),
            p95_fn_loc,
            fns_gt_100,
            dup_intra,
            dup_cross,
            panics,
            oracle_gaps,
        );

        let mut top_files: Vec<(String, usize, usize)> = fms
            .iter()
            .map(|f| (f.rel.clone(), f.prod_loc, f.panics))
            .collect();
        top_files.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        top_files.truncate(5);

        all_fns.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0)));
        let top_fns = all_fns.into_iter().take(5).collect();

        subsystems.push(SubsystemReport {
            slug: sub.slug,
            title: sub.title,
            files: fms.len(),
            prod_loc,
            big_files,
            max_file_loc: max_fm.map_or(0, |f| f.prod_loc),
            max_file_rel: max_fm.map_or_else(String::new, |f| f.rel.clone()),
            fns: fms.iter().map(|f| f.fn_locs.len()).sum(),
            p95_fn_loc,
            fns_gt_100,
            max_nesting,
            dup_intra_pct: round1(dup_intra),
            dup_cross_pct: round1(dup_cross),
            panics,
            unsafe_cnt,
            disallowed_allows,
            direct_vfs_handles,
            oracles,
            oracle_gaps,
            det_struct,
            top_files,
            top_fns,
        });
    }

    Ok(FullReport {
        subsystems,
        top_clone_pairs,
    })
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
    let _ = writeln!(out, "### Subsystem Deterministic Health Report\n");
    let _ = writeln!(
        out,
        "| Subsystem | Prod LOC | Files (>1.5k) | Max file | fn p95 (>100) | Dup intra/cross % | Panics | VFS Hdl | Oracle gaps | Det-Struct |"
    );
    let _ = writeln!(
        out,
        "| --- | ---: | :---: | --- | :---: | :---: | ---: | ---: | :---: | :---: |"
    );
    for r in &rows {
        let max_name = Path::new(&r.max_file_rel)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("-");
        let _ = writeln!(
            out,
            "| `{}` {} | {} | {} ({}) | {} `{}` | {} ({}) | {:.1}% / {:.1}% | {} | {} | {} | **{:.1}** |",
            r.slug,
            r.title,
            fmt_commas(r.prod_loc),
            r.files,
            r.big_files,
            fmt_commas(r.max_file_loc),
            max_name,
            r.p95_fn_loc,
            r.fns_gt_100,
            r.dup_intra_pct,
            r.dup_cross_pct,
            r.panics,
            r.direct_vfs_handles,
            r.oracle_gaps,
            r.det_struct,
        );
    }

    if filter.is_none() {
        let tot_loc: usize = rows.iter().map(|r| r.prod_loc).sum();
        let tot_files: usize = rows.iter().map(|r| r.files).sum();
        let tot_big: usize = rows.iter().map(|r| r.big_files).sum();
        let tot_fns100: usize = rows.iter().map(|r| r.fns_gt_100).sum();
        let tot_panics: usize = rows.iter().map(|r| r.panics).sum();
        let tot_vfs: usize = rows.iter().map(|r| r.direct_vfs_handles).sum();
        let tot_gaps: usize = rows.iter().map(|r| r.oracle_gaps).sum();
        let _ = writeln!(
            out,
            "| **TOTAL (12 core crates)** | **{}** | **{} ({})** | — | **— ({})** | — | **{}** | **{}** | **{}** | — |",
            fmt_commas(tot_loc),
            tot_files,
            tot_big,
            tot_fns100,
            tot_panics,
            tot_vfs,
            tot_gaps,
        );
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
        let _ = writeln!(out, "\n#### Largest production files in `{}`", r.slug);
        for (rel, loc, panics) in &r.top_files {
            let _ = writeln!(
                out,
                "- `{rel}` — {} LOC ({panics} panic/unwrap sites)",
                fmt_commas(*loc)
            );
        }
        let _ = writeln!(out, "\n#### Longest production functions in `{}`", r.slug);
        for (rel, name, line, loc) in &r.top_fns {
            let _ = writeln!(out, "- `{rel}:{line}` `{name}` — {loc} LOC");
        }
    }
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
                "max_nesting": r.max_nesting,
                "dup_intra_pct": r.dup_intra_pct,
                "dup_cross_pct": r.dup_cross_pct,
                "panics": r.panics,
                "unsafe": r.unsafe_cnt,
                "disallowed_allows": r.disallowed_allows,
                "direct_vfs_handles": r.direct_vfs_handles,
                "oracles": oracles,
                "oracle_gaps": r.oracle_gaps,
                "det_struct": r.det_struct,
            })
        })
        .collect();
    let pairs: Vec<JsonValue> = report
        .top_clone_pairs
        .iter()
        .map(|(a, b, c)| json!({"file_a": a, "file_b": b, "shared_shingles": c}))
        .collect();
    let payload = json!({
        "subsystems": subs,
        "top_clone_pairs": pairs,
        "totals": {
            "files": report.subsystems.iter().map(|r| r.files).sum::<usize>(),
            "prod_loc": report.subsystems.iter().map(|r| r.prod_loc).sum::<usize>(),
            "big_files": report.subsystems.iter().map(|r| r.big_files).sum::<usize>(),
            "fns": report.subsystems.iter().map(|r| r.fns).sum::<usize>(),
            "fns_gt_100": report.subsystems.iter().map(|r| r.fns_gt_100).sum::<usize>(),
            "panics": report.subsystems.iter().map(|r| r.panics).sum::<usize>(),
            "unsafe": report.subsystems.iter().map(|r| r.unsafe_cnt).sum::<usize>(),
            "disallowed_allows": report.subsystems.iter().map(|r| r.disallowed_allows).sum::<usize>(),
            "direct_vfs_handles": report.subsystems.iter().map(|r| r.direct_vfs_handles).sum::<usize>(),
            "oracle_gaps": report.subsystems.iter().map(|r| r.oracle_gaps).sum::<usize>(),
        },
    });
    serde_json::to_string_pretty(&payload).map_err(|e| format!("json serialize: {e}"))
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

pub(crate) fn run(root: &Path, mode: HealthMode) -> Result<String, String> {
    match mode {
        HealthMode::CheckCoverage => check_coverage(root),
        HealthMode::Markdown => {
            let report = build_report(root)?;
            format_markdown(&report, None)
        }
        HealthMode::Json => {
            let report = build_report(root)?;
            let mut s = format_json(&report)?;
            s.push('\n');
            Ok(s)
        }
        HealthMode::Subsystem(slug) => {
            let report = build_report(root)?;
            format_markdown(&report, Some(&slug))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn inline_test_modules_doc_comments_and_hygiene_are_counted_accurately() {
        let src = r##"
use std::collections::HashMap;

trait Tr {
    fn sig_only(&self) -> usize;
}

/// Doc comments mentioning `.unwrap()` or `panic!()` must be ignored.
pub fn prod_fn<'a>(s: &'a str) -> usize {
    let raw = r#"panic!("not real") .unwrap()"#;
    let ch = 'a';
    let _ = (s, raw, ch);
    /* nested /* comment .expect("ignored") */ still comment */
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
        assert_eq!(fm.panics, 2);
        assert_eq!(fm.disallowed_allows, 1);
        assert_eq!(fm.unsafe_cnt, 0);
        let names: Vec<&str> = fm.fn_locs.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(names, vec!["prod_fn", "kept"]);
        assert!(fm.prod_loc > 10);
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
        let clean = compute_det_struct_score(1500, 0.0, 600, 80, 40, 0, 0.0, 0.0, 0, 0);
        let messy = compute_det_struct_score(12000, 0.85, 3500, 200, 160, 40, 35.0, 5.0, 30, 3);
        assert_eq!(clean, 10.0);
        assert!(messy < 4.0, "messy={messy}");
        assert!(messy >= 0.0);
    }

    #[test]
    fn live_repo_has_full_coverage_and_valid_oracles() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let msg = check_coverage(&root).unwrap();
        assert!(msg.contains("0 unassigned"), "msg={msg}");
    }
}
