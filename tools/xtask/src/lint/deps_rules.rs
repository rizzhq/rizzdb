//! Workspace crate dependency direction, hidden-call, and lock re-export lint rules (ADR-0041).

use crate::tokens::{Kind, Tok, direct, path_sep};
use std::collections::BTreeSet;

use super::Source;

/// Foundation types `rizzdb-txn` re-exports with `#[doc(hidden)]` methods, and the one engine
/// function that hands out a subscription (ADR-0041 decision 7).
const HIDDEN_NAMES: [&str; 6] = [
    "Subscription",
    "Published",
    "LockStats",
    "WaitHistogram",
    "Timed",
    "subscribe_at_current",
];
/// Hidden methods with distinctive names, reported after `.` or `::` on any receiver.
const HIDDEN_METHODS: [&str; 7] = [
    "with_locks",
    "without_patches",
    "queued_mutations",
    "lock_ranked",
    "lock_std",
    "record_wait",
    "as_request",
];
/// Query-layer cancellation types and receiver names unrelated to `rizzdb-txn`'s hidden
/// `Subscription::cancel` (ADR-0041 decision 7).
const ALLOWED_CANCEL_TYPES: [&str; 4] = ["CancelToken", "ExecCtx", "QueryControl", "BudgetGuard"];
const ALLOWED_CANCEL_RECEIVERS: [&str; 6] =
    ["ctx", "token", "budget", "guard", "control", "cancel"];

fn is_call(t: &[Tok], i: usize) -> bool {
    match t.get(i + 1) {
        Some(Tok {
            kind: Kind::Open('(', _),
            ..
        }) => true,
        Some(_) if path_sep(t, i + 1) => t.get(i + 3).is_some_and(|x| x.is_punct('<')),
        _ => false,
    }
}

fn is_allowed_cancel_receiver(ident: &str) -> bool {
    let lower = ident.to_ascii_lowercase();
    ALLOWED_CANCEL_RECEIVERS
        .iter()
        .any(|suffix| lower == *suffix || lower.ends_with(&format!("_{suffix}")))
}

/// Phase 29c (ADR-0041 decision 7): code of `rizzdb-query` or `rizzdb-bench` that names a hidden
/// foundation type or calls a distinctive hidden method. `.cancel` / `::cancel` only flags calls
/// (`(` or turbofish) on receivers outside query-layer cancellation helpers (`CancelToken`,
/// `ExecCtx`, `BudgetGuard`, `QueryControl`).
pub(crate) fn hidden_calls(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let mut out = BTreeSet::new();
    for i in src.all() {
        let Some(name) = t[i].ident() else { continue };
        let after_dot = i >= 1 && t[i - 1].is_punct('.');
        let after_sep = i >= 2 && path_sep(t, i - 2);
        let after_path = after_dot || after_sep;
        if HIDDEN_NAMES.contains(&name) || (HIDDEN_METHODS.contains(&name) && after_path) {
            out.insert(t[i].line);
            continue;
        }
        if name == "cancel" && after_path && is_call(t, i) {
            let allowed = if after_sep {
                i >= 3
                    && t[i - 3]
                        .ident()
                        .is_some_and(|ty| ALLOWED_CANCEL_TYPES.contains(&ty))
            } else {
                i >= 2 && t[i - 2].ident().is_some_and(is_allowed_cancel_receiver)
            };
            if !allowed {
                out.insert(t[i].line);
            }
        }
    }
    out
}

/// The two re-exports of `rizzdb_sync::locks` that `rizzdb-txn` may have (ADR-0041 decision 8),
/// by file name directly under `src/`.
const LOCK_REEXPORTS: [(&str, &str); 2] = [
    (
        "locks.rs",
        "pub use rizzdb_sync::locks::{BUCKETS, LockClass, LockStats, LockStatsSnapshot, WORK_BOUND, rank};",
    ),
    ("lib.rs", "pub use rizzdb_sync::locks::WaitHistogram;"),
];

/// Phase 29c (ADR-0041 decision 8): every `pub use` of `rizzdb_sync::locks` in `src` other than
/// the allowed one of its file, as `(line, statement)`; the second value says whether the file
/// holds its allowed re-export. A re-export through another path is not followed.
pub(crate) fn lock_reexports(src: &Source) -> (Vec<(usize, String)>, bool) {
    let t = &src.toks;
    let base = src.rel.rsplit('/').next().unwrap_or("");
    let allowed = LOCK_REEXPORTS
        .iter()
        .find(|(file, _)| *file == base && src.rel.ends_with(&format!("/src/{file}")))
        .map(|(_, stmt)| stmt.replace(' ', ""));
    let (mut found, mut seen) = (Vec::new(), false);
    for i in src.all() {
        if !(t[i].is_ident("pub") && t.get(i + 1).is_some_and(|x| x.is_ident("use"))) {
            continue;
        }
        let mut j = i + 2;
        if path_sep(t, j) {
            j += 2;
        }
        if !(t.get(j).is_some_and(|x| x.is_ident("rizzdb_sync")) && path_sep(t, j + 1)) {
            continue;
        }
        let names_locks = match t.get(j + 3) {
            Some(x) if x.is_ident("locks") => true,
            Some(x) => x
                .opens('{')
                .is_some_and(|close| (j + 4..close).any(|k| t[k].is_ident("locks"))),
            None => false,
        };
        let Some(end) = direct(t, i..t.len())
            .into_iter()
            .find(|&k| t[k].is_punct(';'))
        else {
            continue;
        };
        if !names_locks {
            continue;
        }
        let stmt: String = (i..=end)
            .map(|k| match &t[k].kind {
                Kind::Ident(s) | Kind::Lit(s) => s.clone(),
                Kind::Punct(c) | Kind::Open(c, _) | Kind::Close(c) => c.to_string(),
            })
            .collect();
        if allowed.as_deref() == Some(stmt.as_str()) {
            seen = true;
        } else {
            found.push((t[i].line, stmt));
        }
    }
    (found, seen)
}

/// Complete allowed workspace-to-workspace dependency DAG (ADR-0041): `(crate, normal_deps,
/// dev_deps)`. Every root workspace member must appear here; any new crate or edge requires
/// updating this table and amending `ADR-0041`.
///
/// Experimental crates under `experimental/` (`EXPERIMENTAL_CRATES`) are outside the root
/// workspace and forbidden from production core crates (`rizzdb`, `rizzdb-server`, engine layers).
const EXPERIMENTAL_CRATES: [&str; 4] = [
    "rizzdb-events",
    "rizzdb-http",
    "rizzdb-otel",
    "rizzlang-slab-cache",
];

pub(super) const WORKSPACE_DAG: [(&str, &[&str], &[&str]); 20] = [
    ("xtask", &[], &[]),
    ("rizzdb-seed", &[], &[]),
    ("rizzdb-wire", &[], &[]),
    ("rizzdb-core", &[], &["rizzdb-seed"]),
    ("rizzdb-sql", &["rizzdb-core"], &[]),
    ("rizzdb-model", &["rizzdb-core", "rizzdb-seed"], &[]),
    (
        "rizzdb-log",
        &["rizzdb-core", "rizzdb-wire"],
        &["rizzdb-model", "rizzdb-seed"],
    ),
    ("rizzdb-sync", &["rizzdb-core", "rizzdb-log"], &[]),
    (
        "rizzdb-lsm",
        &["rizzdb-core", "rizzdb-log", "rizzdb-wire"],
        &["rizzdb-seed"],
    ),
    (
        "rizzdb-store",
        &[
            "rizzdb-sync",
            "rizzdb-core",
            "rizzdb-funcs",
            "rizzdb-log",
            "rizzdb-lsm",
        ],
        &["rizzdb-seed"],
    ),
    (
        "rizzdb-index",
        &[
            "rizzdb-sync",
            "rizzdb-core",
            "rizzdb-funcs",
            "rizzdb-log",
            "rizzdb-wire",
        ],
        &["rizzdb-seed"],
    ),
    (
        "rizzdb-seg",
        &[
            "rizzdb-sync",
            "rizzdb-core",
            "rizzdb-index",
            "rizzdb-log",
            "rizzdb-lsm",
            "rizzdb-store",
        ],
        &["rizzdb-seed"],
    ),
    (
        "rizzdb-txn",
        &[
            "rizzdb-sync",
            "rizzdb-core",
            "rizzdb-index",
            "rizzdb-log",
            "rizzdb-lsm",
            "rizzdb-seg",
            "rizzdb-store",
        ],
        &["rizzdb-model", "rizzdb-seed"],
    ),
    ("rizzdb-funcs", &["rizzdb-core"], &[]),
    (
        "rizzdb-exec",
        &["rizzdb-core", "rizzdb-funcs", "rizzdb-sql", "rizzdb-txn"],
        &["rizzdb-log", "rizzdb-seed"],
    ),
    (
        "rizzdb-query",
        &["rizzdb-core", "rizzdb-exec", "rizzdb-sql", "rizzdb-txn"],
        &["rizzdb-log", "rizzdb-model", "rizzdb-seed"],
    ),
    (
        "rizzdb",
        &["rizzdb-core", "rizzdb-log", "rizzdb-query", "rizzdb-txn"],
        &[],
    ),
    (
        "rizzdb-server",
        &[
            "rizzdb",
            "rizzdb-core",
            "rizzdb-log",
            "rizzdb-query",
            "rizzdb-txn",
        ],
        &[],
    ),
    ("rizzdb-demo-shop", &["rizzdb"], &["rizzdb-server"]),
    (
        "rizzdb-bench",
        &[
            "rizzdb",
            "rizzdb-core",
            "rizzdb-log",
            "rizzdb-lsm",
            "rizzdb-model",
            "rizzdb-query",
            "rizzdb-txn",
        ],
        &["rizzdb-seed"],
    ),
];

pub(super) fn is_workspace_crate(name: &str) -> bool {
    WORKSPACE_DAG.iter().any(|(c, _, _)| *c == name)
}

/// ADR-0041: a dependency edge `from -> to (kind)` against the workspace DAG. Every
/// workspace-to-workspace (and workspace-to-experimental) edge is allow-listed in [`WORKSPACE_DAG`]
/// (a crate's dev edge to itself is excepted), and `rizzdb-sync` / `rizzdb-index` also allow-list
/// their external dependencies.
pub(crate) fn edge_violates(from: &str, to: &str, kind: &str) -> bool {
    const BASE_OUT: [&str; 4] = ["rizzdb-core", "rizzdb-log", "loom", "shuttle"];
    const INDEX_OUT: [&str; 8] = [
        "rizzdb-core",
        "rizzdb-funcs",
        "rizzdb-log",
        "rizzdb-sync",
        "rizzdb-wire",
        "roaring",
        "zerocopy",
        "loom",
    ];
    const INDEX_DEV: [&str; 4] = ["rizzdb-seed", "proptest", "rand", "rand_chacha"];
    if from == to && kind == "dev" {
        return false;
    }
    if from == "rizzdb-sync" {
        return !BASE_OUT.contains(&to);
    }
    if from == "rizzdb-index" {
        return !INDEX_OUT.contains(&to) && !(kind == "dev" && INDEX_DEV.contains(&to));
    }
    if is_workspace_crate(to) || EXPERIMENTAL_CRATES.contains(&to) {
        let Some((_, normal, dev)) = WORKSPACE_DAG.iter().find(|(c, _, _)| *c == from) else {
            return true;
        };
        return match kind {
            "normal" => !normal.contains(&to),
            "dev" => !normal.contains(&to) && !dev.contains(&to),
            _ => true,
        };
    }
    false
}

/// The edge rule over lines of the form `FROM -> TO (KIND)` (the fixture's form).
pub(crate) fn edge_lines(src: &Source) -> BTreeSet<usize> {
    (1..=src.lines.len())
        .filter(|&l| {
            let line = src.lines[l - 1].split("//").next().unwrap_or("");
            let f: Vec<&str> = line.split_whitespace().collect();
            f.len() == 4
                && f[1] == "->"
                && edge_violates(
                    f[0],
                    f[2],
                    f[3].trim_start_matches('(').trim_end_matches(')'),
                )
        })
        .collect()
}
