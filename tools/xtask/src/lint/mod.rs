//! `cargo xtask check-disallowed`: the source lints of the repository.
//!
//! Each rule keeps an invariant that the compiler does not (a decision of an ADR or a phase
//! spec, named at the rule). A rule that reads Rust reads tokens ([`crate::tokens`]), so
//! comments and literals are not code, a path or a call may span lines, and the input of a
//! macro is checked like other code. The rules that forbid a word everywhere, comments
//! included, read lines.
//!
//! Every rule has a fixture under `tests/fixtures/`; a run first proves on it that the rule
//! fires: the rule must report exactly the fixture's lines marked `// VIOLATION:`.

mod adr_rules;
mod deps_rules;
mod doc_rules;
mod error_rules;
mod memory_rules;
mod query_rules;
mod recursion_rules;
mod runner;
mod safety_rules;
mod symbol_rules;
#[cfg(test)]
mod tests;
mod trait_rules;

pub(crate) use deps_rules::{edge_lines, edge_violates, hidden_calls, lock_reexports};
pub(crate) use doc_rules::{
    broken_links, living_spec_content_lines, markdown_syntax_errors, unlinked_adr_refs,
    unlinked_source_refs, user_doc_leaks,
};
pub(crate) use error_rules::{
    error_classifier_wildcards, error_string_matching, result_string_errors,
};
pub(crate) use memory_rules::{
    byte_estimator_wildcards, memory_method_bans, unbounded_dynamic_allocations,
    unmetered_decode_calls,
};
pub(crate) use query_rules::{
    CODEC_FNS, canonical_semantics, dispatch_uses, limit_uses, scope_rules, slot_reads,
    thread_locals, unbudgeted_blob_reads, whole_reads,
};
pub(crate) use recursion_rules::unbounded_recursion;
pub(crate) use safety_rules::{
    bare_cargo_bin_exe, index_gates, loom_names, model_uses, raw_parts_uses, std_locks,
    test_feature_cfgs, testing_gates, tree_features, unranked_sync_locks, unsafe_words,
};
pub(crate) use symbol_rules::{WorkspaceSymbols, unverified_symbol_refs};
#[cfg(test)]
pub(crate) use trait_rules::{
    check_trait_impls_in_source, check_wrapper_forwarding_in_source, disallowed_allow_attrs,
    forbidden_prod_lint_attrs,
};

use crate::tokens::{Item, Tok, direct, items, lex};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub(crate) type Res<T> = Result<T, String>;
/// A rule: the lines of a file it reports.
pub(crate) type Rule<'a> = &'a dyn Fn(&Source) -> BTreeSet<usize>;
/// A fail-closed rule (`syn`-based): returns `Err` on parse error instead of silently passing.
pub(crate) type FallibleRule<'a> = &'a dyn Fn(&Source) -> Res<BTreeSet<usize>>;

/// A file read for a rule.
pub(crate) struct Source {
    /// The path as reported: relative to the repository root, `/`-separated.
    pub(crate) rel: String,
    pub(crate) lines: Vec<String>,
    pub(crate) toks: Vec<Tok>,
}

impl Source {
    /// Reads `path` as lines only (for the rules that read text, and files that are not Rust).
    pub(super) fn text(root: &Path, path: &Path) -> Res<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", rel(root, path)))?;
        Ok(Self::from_text(&rel(root, path), &text))
    }

    pub(super) fn from_text(rel: &str, text: &str) -> Self {
        Self {
            rel: rel.to_owned(),
            lines: text.lines().map(str::to_owned).collect(),
            toks: Vec::new(),
        }
    }

    /// Reads and lexes `path`.
    pub(super) fn rust(root: &Path, path: &Path) -> Res<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", rel(root, path)))?;
        Self::from_rust(&rel(root, path), &text)
    }

    pub(crate) fn from_rust(rel: &str, text: &str) -> Res<Self> {
        let mut src = Self::from_text(rel, text);
        src.toks = lex(text).map_err(|e| format!("{rel}: {e}"))?;
        Ok(src)
    }

    pub(super) fn all(&self) -> Range<usize> {
        0..self.toks.len()
    }

    /// The report line of a 1-based source line.
    pub(super) fn report(&self, line: usize) -> String {
        format!(
            "{}:{}: {}",
            self.rel,
            line,
            self.lines.get(line - 1).map_or("", String::as_str)
        )
    }
}

pub(super) fn rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Whether `line` holds `word` with no `extra` character and no identifier character directly
/// before or after it.
pub(super) fn has_word(line: &str, word: &str, extra: &str) -> bool {
    let boundary = |c: Option<char>| c.is_none_or(|c| !ident_char(c) && !extra.contains(c));
    line.match_indices(word).any(|(at, _)| {
        boundary(line[..at].chars().next_back()) && boundary(line[at + word.len()..].chars().next())
    })
}

/// Visits the items of `range` and, recursively, of every group inside them. `visit` returns
/// `None` to skip an item with everything in it, or the context for the item's groups.
pub(super) fn walk<C: Clone>(
    toks: &[Tok],
    range: Range<usize>,
    ctx: &C,
    visit: &mut impl FnMut(&Item, &C) -> Option<C>,
) {
    for item in items(toks, range) {
        let Some(inner) = visit(&item, ctx) else {
            continue;
        };
        for i in direct(toks, item.body.clone()) {
            if let Some(close) = toks[i].close() {
                walk(toks, i + 1..close, &inner, visit);
            }
        }
    }
}

/// A line allowed by a marker comment (`// slot:`, `// legacy:`): the marker is on the line
/// itself, or on the line before when that line is not itself a use.
pub(super) fn marked(src: &Source, line: usize, marker: &str, uses: &BTreeSet<usize>) -> bool {
    let has = |l: usize| {
        src.lines
            .get(l - 1)
            .is_some_and(|text| text.contains(marker))
    };
    has(line) || (line > 1 && has(line - 1) && !uses.contains(&(line - 1)))
}

// --- The rules. Each returns the lines it reports. ---

// --- The driver. ---

/// The files under `dirs` (recursively, `target` directories skipped) that `keep` accepts,
/// sorted.
pub(super) fn files(dirs: &[PathBuf], keep: &dyn Fn(&Path) -> bool) -> Res<Vec<PathBuf>> {
    fn visit(dir: &Path, keep: &dyn Fn(&Path) -> bool, out: &mut Vec<PathBuf>) -> Res<()> {
        let entries =
            std::fs::read_dir(dir).map_err(|e| format!("cannot list {}: {e}", dir.display()))?;
        for entry in entries {
            let path = entry
                .map_err(|e| format!("cannot list {}: {e}", dir.display()))?
                .path();
            if path.is_dir() {
                if path
                    .file_name()
                    .is_none_or(|n| n != "target" && n != ".git" && n != "node_modules")
                {
                    visit(&path, keep, out)?;
                }
            } else if keep(&path) {
                out.push(path);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    for dir in dirs {
        visit(dir, keep, &mut out)?;
    }
    out.sort();
    Ok(out)
}

pub(super) fn is_rust(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "rs")
}

/// A Rust file that is not a test file by its name (`*tests.rs`, `*_loom.rs`, `*_kani.rs`, or
/// under `src/**/tests/`).
pub(super) fn is_production_name(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    let mut after_src = false;
    let in_src_tests = path.components().any(|c| {
        if c.as_os_str() == "src" {
            after_src = true;
            false
        } else {
            after_src && c.as_os_str() == "tests"
        }
    });
    is_rust(path)
        && !in_src_tests
        && !name.ends_with("tests.rs")
        && !name.ends_with("_loom.rs")
        && !name.ends_with("_kani.rs")
}

/// The `src` directory of every crate under `crates/`.
pub(super) fn crate_srcs(root: &Path) -> Res<Vec<PathBuf>> {
    let dir = root.join("crates");
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&dir).map_err(|e| format!("cannot list crates/: {e}"))? {
        let src = entry
            .map_err(|e| format!("cannot list crates/: {e}"))?
            .path()
            .join("src");
        if src.is_dir() {
            out.push(src);
        }
    }
    out.sort();
    Ok(out)
}

pub(super) struct Lint<'a> {
    pub(super) root: &'a Path,
    pub(super) rust_cache: RefCell<HashMap<PathBuf, Rc<Source>>>,
}

/// Runs every rule; the error is the first failing rule's report.
pub(crate) fn check_disallowed(root: &Path) -> Res<()> {
    let lint = Lint::new(root);
    lint.clippy_config()?;
    lint.slot()?;
    lint.std_locks()?;
    lint.unranked_sync_locks()?;
    lint.dispatch()?;
    lint.unsafe_code()?;
    lint.loom()?;
    lint.bin_exe()?;
    lint.raw_parts()?;
    lint.canonical_semantics()?;
    lint.query_limits()?;
    lint.whole_range_reads()?;
    lint.budgeted_blob_reads()?;
    lint.thread_local_state()?;
    lint.scope_rules()?;
    lint.testing_feature()?;
    lint.index_gates()?;
    lint.model()?;
    lint.references()?;
    lint.user_docs()?;
    lint.memory_accounting()?;
    lint.recursion_budgets()?;
    lint.disallowed_allows()?;
    lint.trait_conformance()?;
    lint.result_string_errors()?;
    lint.error_string_matching()?;
    lint.error_classifier_wildcards()?;
    lint.foundation()
}
