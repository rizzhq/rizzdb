//! Safety, concurrency (`loom`, `std::sync`), and test-feature isolation lint rules.

use crate::tokens::{Item, Kind, Tok, attr_args, direct, has_feature, named, path_sep, test_only};
use std::collections::BTreeSet;
use std::ops::Range;

use syn::visit::{self, Visit};

use super::memory_rules::{is_test_or_testing_attr, parse_syn_file};
use super::{Res, Source, marked, walk};

/// `ADR-0113` / `docs/internals/crates-and-errors.md`: the identifier/keyword `unsafe` or `unsafe_code` in Rust tokens (ignoring string/char
/// literals and comments).
pub(crate) fn unsafe_words(src: &Source) -> BTreeSet<usize> {
    src.toks
        .iter()
        .filter(|t| matches!(t.ident(), Some("unsafe" | "unsafe_code")))
        .map(|t| t.line)
        .collect()
}

const LOOM_MODULES: [&str; 3] = ["loom_tests", "loom_flag", "loom_read_guard"];

/// Phase 28 ("Check commands"): the loom command selects its tests by the filter `loom_`.
/// No `fn` or `mod` name contains `loom_` after another character (`bloom_x` would match the
/// filter). A `fn` or `mod` whose name starts with `loom_` is allowed only in a loom file
/// (`loom_tests.rs`, `*_loom.rs`, under `loom_read_guard/`), inside an allowed loom module, or,
/// for a module, as `mod loom_tests`, `mod loom_flag` or `mod loom_read_guard` with a `cfg`
/// naming `loom` and no `not(loom`. A module declared from a loom file (`mod x_loom`, or a
/// `#[path]` to one) carries that cfg as well. A name a macro generates is not seen.
pub(crate) fn loom_names(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let loom_file = src.rel.ends_with("/loom_tests.rs")
        || src.rel == "loom_tests.rs"
        || src.rel.ends_with("_loom.rs")
        || src.rel.contains("/loom_read_guard/")
        || src.rel.starts_with("loom_read_guard/");
    let mut out = BTreeSet::new();
    walk(t, src.all(), &loom_file, &mut |item, &free| {
        let gated = item.attrs.iter().any(|attr| {
            attr_args(t, attr, "cfg").is_some_and(|args| {
                args.clone().any(|i| t[i].is_ident("loom"))
                    && !args.clone().any(|i| {
                        t[i].is_ident("not")
                            && t[i + 1].opens('(').is_some()
                            && t.get(i + 2).is_some_and(|x| x.is_ident("loom"))
                    })
            })
        });
        let path_loom = item.attrs.iter().any(|attr| {
            attr.len() == 3
                && t[attr.start].is_ident("path")
                && matches!(&t[attr.start + 2].kind, Kind::Lit(s)
                    if s.ends_with("_loom.rs\"") || s.ends_with("loom_tests.rs\""))
        });
        let mut inner = free;
        if let Some((name, at)) = named(t, item, "fn")
            && (name[1..].contains("loom_") || (!free && name.starts_with("loom_")))
        {
            out.insert(t[at].line);
        }
        if let Some((name, at)) = named(t, item, "mod") {
            let allowed = LOOM_MODULES.contains(&name) && gated;
            let mut bad = name[1..].contains("loom_");
            if !free {
                bad |= name.starts_with("loom_") && !allowed;
                bad |= (path_loom || name.ends_with("_loom")) && !gated;
            }
            if bad {
                out.insert(t[at].line);
            }
            inner = free || allowed;
        }
        Some(inner)
    });
    out
}

/// Phase 29a (criterion 6): `Column::raw_parts_mut` named in code outside test code.
pub(crate) fn raw_parts_uses(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let mut out = BTreeSet::new();
    walk(t, src.all(), &(), &mut |item, ()| {
        if test_only(t, item) {
            return None;
        }
        out.extend(
            direct(t, item.body.clone())
                .into_iter()
                .filter(|&i| t[i].is_ident("raw_parts_mut"))
                .map(|i| t[i].line),
        );
        Some(())
    });
    out
}

/// Phase 29a (criterion 4a): a line of `cargo tree -e features,no-dev` that names a `testing`
/// or `verify` feature.
pub(crate) fn tree_features(src: &Source) -> BTreeSet<usize> {
    (1..=src.lines.len())
        .filter(|&l| {
            let line = &src.lines[l - 1];
            line.contains("feature \"testing\"") || line.contains("feature \"verify\"")
        })
        .collect()
}

/// Phase 29a (criterion 4b): a `pub` or `pub(crate)` `mod testing` or `struct TestHooks` has
/// the attribute `#[cfg(feature = "testing")]`, exactly; a `pub(crate)` one may have exactly
/// `#[cfg(test)]` instead (a unit-test helper, which no other crate can reach).
pub(crate) fn testing_gates(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let mut out = BTreeSet::new();
    walk(t, src.all(), &(), &mut |item, ()| {
        let at = match (named(t, item, "mod"), named(t, item, "struct")) {
            (Some(("testing", at)), _) | (_, Some(("TestHooks", at))) => at,
            _ => return Some(()),
        };
        let start = item.body.start;
        if !t[start].is_ident("pub") {
            return Some(());
        }
        let crate_visible = t[start + 1]
            .opens('(')
            .is_some_and(|close| close == start + 3 && t[start + 2].is_ident("crate"));
        let exactly = |attr: &Range<usize>, check: &dyn Fn(Range<usize>) -> bool| {
            attr_args(t, attr, "cfg").is_some_and(check)
        };
        let feature = item.attrs.iter().any(|a| {
            exactly(a, &|args: Range<usize>| {
                args.len() == 3 && has_feature(t, args, "testing")
            })
        });
        let unit = item.attrs.iter().any(|a| {
            exactly(a, &|args: Range<usize>| {
                args.len() == 1 && t[args.start].is_ident("test")
            })
        });
        if !feature && !(crate_visible && unit) {
            out.insert(t[at].line);
        }
        Some(())
    });
    out
}

/// Phase 29a (criterion 4c): a `cfg(...)`, `cfg!(...)` or `cfg_attr(...)` that names both
/// `test` and `feature = "testing"` (the feature only, never `any(test, ...)`).
pub(crate) fn test_feature_cfgs(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let mut out = BTreeSet::new();
    for i in src.all() {
        if !(t[i].is_ident("cfg") || t[i].is_ident("cfg_attr")) {
            continue;
        }
        let open = if t.get(i + 1).is_some_and(|x| x.is_punct('!')) {
            i + 2
        } else {
            i + 1
        };
        let Some(close) = t.get(open).and_then(|x| x.opens('(')) else {
            continue;
        };
        let args = open + 1..close;
        if args.clone().any(|k| t[k].is_ident("test")) && has_feature(t, args, "testing") {
            out.insert(t[i].line);
        }
    }
    out
}

/// Phase 29c (review of item 7, F3): in `rizzdb-index`, an item whose doc comment starts with
/// `**Test support**` or `**Test only**` (the bold may hold a trailing colon) has a `cfg`
/// requiring `feature = "testing"` on itself or on an enclosing block.
pub(crate) fn index_gates(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let doc = |attr: &Range<usize>| match (attr.len(), &t[attr.start].kind) {
        (3, Kind::Ident(name)) if name == "doc" => match &t[attr.start + 2].kind {
            Kind::Lit(s) => Some(
                s.trim_start_matches(['r', '#', '"'])
                    .trim_start()
                    .to_owned(),
            ),
            _ => None,
        },
        _ => None,
    };
    let gated = |item: &Item| {
        item.attrs.iter().any(|attr| {
            attr_args(t, attr, "cfg").is_some_and(|args| {
                has_feature(t, args.clone(), "testing")
                    && !args.clone().any(|i| {
                        t[i].is_ident("not")
                            && t[i + 1].opens('(').is_some_and(|close| {
                                close == i + 5 && has_feature(t, i + 2..close, "testing")
                            })
                    })
            })
        })
    };
    let mut out = BTreeSet::new();
    walk(t, src.all(), &false, &mut |item, &enclosing| {
        let own = gated(item);
        let marker = item.attrs.iter().find_map(doc).is_some_and(|text| {
            [
                "**Test support**",
                "**Test support:**",
                "**Test only**",
                "**Test only:**",
            ]
            .iter()
            .any(|m| text.starts_with(m))
        });
        if marker && !own && !enclosing && !item.body.is_empty() {
            out.insert(t[item.body.start].line);
        }
        Some(enclosing || own)
    });
    out
}

/// Phase 29b (M4, step Q3): `rizzdb_model` named in code (test code included).
pub(crate) fn model_uses(src: &Source) -> BTreeSet<usize> {
    src.toks
        .iter()
        .filter(|t| t.is_ident("rizzdb_model"))
        .map(|t| t.line)
        .collect()
}

/// Whether an item is gated on `#[cfg(feature = "testing")]`.
pub(super) fn testing_only(toks: &[Tok], item: &Item) -> bool {
    item.attrs.iter().any(|attr| {
        attr_args(toks, attr, "cfg").is_some_and(|args| has_feature(toks, args, "testing"))
    })
}

/// Scans `use` items in `src` (outside test/testing items) for imports of `std::sync::Mutex` or
/// `std::sync::RwLock`.
fn std_sync_imports(src: &Source) -> (bool, bool) {
    let t = &src.toks;
    let (mut has_mutex, mut has_rwlock) = (false, false);
    walk(t, src.all(), &(), &mut |item, ()| {
        if test_only(t, item) || testing_only(t, item) {
            return None;
        }
        let body = item.body.clone();
        let mut j = body.start;
        if j < body.end && t[j].is_ident("pub") {
            j += 1;
            if j < body.end
                && let Some(close) = t[j].opens('(')
            {
                j = close + 1;
            }
        }
        if j < body.end && t[j].is_ident("use") {
            j += 1;
            if path_sep(t, j) {
                j += 2;
            }
            if j + 5 < body.end
                && t[j].is_ident("std")
                && path_sep(t, j + 1)
                && t[j + 3].is_ident("sync")
                && path_sep(t, j + 4)
            {
                let target = j + 6;
                if t.get(target).is_some_and(|x| x.is_ident("Mutex")) {
                    has_mutex = true;
                } else if t.get(target).is_some_and(|x| x.is_ident("RwLock")) {
                    has_rwlock = true;
                } else if t.get(target).is_some_and(|x| x.is_punct('*')) {
                    has_mutex = true;
                    has_rwlock = true;
                } else if let Some(close) = t.get(target).and_then(|x| x.opens('{')) {
                    for tok in &t[target + 1..close] {
                        if tok.is_ident("Mutex") {
                            has_mutex = true;
                        } else if tok.is_ident("RwLock") {
                            has_rwlock = true;
                        }
                    }
                }
            }
        }
        Some(())
    });
    (has_mutex, has_rwlock)
}

/// Skips an optional turbofish `::<...>` starting at `pos` (where `t[pos]` is `:`), returning the
/// index immediately after `>` if present, else `pos`.
fn skip_turbofish(t: &[Tok], pos: usize) -> usize {
    if !path_sep(t, pos) || !t.get(pos + 2).is_some_and(|x| x.is_punct('<')) {
        return pos;
    }
    let mut depth = 0usize;
    let mut k = pos + 2;
    while k < t.len() {
        if t[k].is_punct('<') {
            depth += 1;
        } else if t[k].is_punct('>') {
            depth -= 1;
            if depth == 0 {
                return k + 1;
            }
        }
        k += 1;
    }
    pos
}

/// Whether `t[pos..]` starts with `::new` or `::default` (optionally after a `::<...>` turbofish).
fn is_ctor_suffix(t: &[Tok], pos: usize) -> bool {
    let after = skip_turbofish(t, pos);
    path_sep(t, after)
        && t.get(after + 2)
            .is_some_and(|x| x.is_ident("new") || x.is_ident("default"))
}

/// ADR-0019: raw `std::sync::{Mutex, RwLock}` constructors and any `std::sync::RwLock` type in
/// engine production code without a `// lock: <rank or justification>` marker (prefer
/// `rizzdb_sync::sync` or `locks::ranked` and document every raw `std::sync` lock explicitly).
pub(crate) fn std_locks(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let (imports_mutex, imports_rwlock) = std_sync_imports(src);
    let mut uses = BTreeSet::new();
    walk(t, src.all(), &(), &mut |item, ()| {
        if test_only(t, item) || testing_only(t, item) {
            return None;
        }
        // Skip `use` statements themselves; imports are handled via `std_sync_imports`.
        let mut head = item.body.start;
        if head < item.body.end && t[head].is_ident("pub") {
            head += 1;
            if head < item.body.end
                && let Some(close) = t[head].opens('(')
            {
                head = close + 1;
            }
        }
        if head < item.body.end && t[head].is_ident("use") {
            return None;
        }
        for i in direct(t, item.body.clone()) {
            // Explicit `std::sync::RwLock` (type or constructor).
            if i + 6 < t.len()
                && t[i].is_ident("std")
                && path_sep(t, i + 1)
                && t[i + 3].is_ident("sync")
                && path_sep(t, i + 4)
                && t[i + 6].is_ident("RwLock")
            {
                uses.insert(t[i + 6].line);
                continue;
            }
            // Explicit `std::sync::Mutex::new` / `default` (including turbofish).
            if i + 6 < t.len()
                && t[i].is_ident("std")
                && path_sep(t, i + 1)
                && t[i + 3].is_ident("sync")
                && path_sep(t, i + 4)
                && t[i + 6].is_ident("Mutex")
                && is_ctor_suffix(t, i + 7)
            {
                uses.insert(t[i + 6].line);
                continue;
            }
            let preceded_by_path = i >= 2 && path_sep(t, i - 2);
            if preceded_by_path {
                continue;
            }
            if (imports_rwlock && t[i].is_ident("RwLock"))
                || (imports_mutex && t[i].is_ident("Mutex") && is_ctor_suffix(t, i + 1))
            {
                uses.insert(t[i].line);
            }
        }
        Some(())
    });
    uses.iter()
        .copied()
        .filter(|&l| !marked(src, l, "// lock:", &uses))
        .collect()
}

/// Unquotes a Rust normal (`"..."`) or raw (`r"..."`, `r#"..."#`) string literal token.
fn unquote_str_lit(raw: &str) -> Option<&str> {
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return Some(inner);
    }
    let rest = raw.strip_prefix('r')?;
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    let after_open = rest.get(hashes..)?.strip_prefix('"')?;
    let end = after_open.len().checked_sub(1 + hashes)?;
    let (inner, close) = after_open.split_at(end);
    let close_hashes = close.strip_prefix('"')?;
    (close_hashes.len() == hashes && close_hashes.bytes().all(|b| b == b'#')).then_some(inner)
}

/// Flags compile-time `env!("CARGO_BIN_EXE_<bin>")` / `option_env!("CARGO_BIN_EXE_<bin>")` calls
/// unless the same file also checks `"NEXTEST_BIN_EXE_<bin>"`, because archived nextest runs
/// (`cargo nextest run --archive-file`) relocate binaries and bake stale paths into `env!`.
pub(crate) fn bare_cargo_bin_exe(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let nextest_bins: BTreeSet<&str> = t
        .iter()
        .filter_map(|tok| match &tok.kind {
            Kind::Lit(raw) => unquote_str_lit(raw)?.strip_prefix("NEXTEST_BIN_EXE_"),
            _ => None,
        })
        .collect();
    let mut out = BTreeSet::new();
    for i in 0..t.len() {
        if !(t[i].is_ident("env") || t[i].is_ident("option_env")) {
            continue;
        }
        if !t.get(i + 1).is_some_and(|x| x.is_punct('!')) {
            continue;
        }
        let Some(close) = t.get(i + 2).and_then(|x| {
            x.opens('(')
                .or_else(|| x.opens('['))
                .or_else(|| x.opens('{'))
        }) else {
            continue;
        };
        if i + 3 < close
            && let Kind::Lit(raw) = &t[i + 3].kind
            && let Some(bin) = unquote_str_lit(raw).and_then(|s| s.strip_prefix("CARGO_BIN_EXE_"))
            && !nextest_bins.contains(bin)
        {
            out.insert(t[i].line);
        }
    }
    out
}

/// Files allowed to name raw `rizzdb_sync::sync::EngineMutex` because the field is acquired
/// exclusively through `LockStats::lock_engine(..., LockClass::Commit)` (`ADR-0019`).
const ENGINE_MUTEX_ALLOW_FILES: &[&str] = &[
    "crates/rizzdb-txn/src/lib.rs",
    "crates/rizzdb-txn/src/open.rs",
];

const UNRANKED_SYNC_FNS: &[&str] = &["lock", "engine_lock", "read", "write"];

fn is_loom_cfg_attr(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("cfg") {
            return false;
        }
        let Ok(meta) = attr.meta.require_list() else {
            return false;
        };
        let tokens = meta.tokens.to_string();
        tokens.contains("loom") && !tokens.contains("not (loom)") && !tokens.contains("not(loom)")
    })
}

fn skip_sync_lock_attrs(attrs: &[syn::Attribute]) -> bool {
    is_test_or_testing_attr(attrs) || is_loom_cfg_attr(attrs)
}

#[derive(Default)]
struct SyncImports {
    sync_mods: BTreeSet<String>,
    fns: BTreeSet<String>,
    engine_mutexes: BTreeSet<String>,
}

fn collect_sync_use_tree(prefix: &[String], tree: &syn::UseTree, out: &mut SyncImports) {
    match tree {
        syn::UseTree::Path(p) => {
            let mut next = prefix.to_vec();
            next.push(p.ident.to_string());
            collect_sync_use_tree(&next, &p.tree, out);
        }
        syn::UseTree::Group(g) => {
            for item in &g.items {
                collect_sync_use_tree(prefix, item, out);
            }
        }
        syn::UseTree::Name(n) => {
            let orig = n.ident.to_string();
            record_sync_import(prefix, &orig, &orig, out);
        }
        syn::UseTree::Rename(r) => {
            record_sync_import(prefix, &r.ident.to_string(), &r.rename.to_string(), out);
        }
        syn::UseTree::Glob(_) => {
            if is_rizzdb_sync_mod(prefix) {
                for name in UNRANKED_SYNC_FNS {
                    out.fns.insert((*name).to_owned());
                }
                out.engine_mutexes.insert("EngineMutex".to_owned());
            }
        }
    }
}

fn is_rizzdb_sync_mod(prefix: &[String]) -> bool {
    matches!(prefix, [a, b] if a == "rizzdb_sync" && b == "sync")
}

fn record_sync_import(prefix: &[String], orig: &str, alias: &str, out: &mut SyncImports) {
    if matches!(prefix, [a] if a == "rizzdb_sync") && orig == "sync" {
        out.sync_mods.insert(alias.to_owned());
        return;
    }
    if is_rizzdb_sync_mod(prefix) {
        if UNRANKED_SYNC_FNS.contains(&orig) {
            out.fns.insert(alias.to_owned());
        } else if orig == "EngineMutex" {
            out.engine_mutexes.insert(alias.to_owned());
        }
    }
}

struct SyncImportCollector {
    imports: SyncImports,
}

impl<'ast> Visit<'ast> for SyncImportCollector {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if skip_sync_lock_attrs(&node.attrs) {
            return;
        }
        visit::visit_item_mod(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if skip_sync_lock_attrs(&node.attrs) {
            return;
        }
        visit::visit_item_fn(self, node);
    }

    fn visit_item_use(&mut self, node: &'ast syn::ItemUse) {
        if skip_sync_lock_attrs(&node.attrs) {
            return;
        }
        collect_sync_use_tree(&[], &node.tree, &mut self.imports);
    }
}

struct UnrankedSyncLocksVisitor<'a> {
    imports: &'a SyncImports,
    allow_engine_mutex: bool,
    hits: BTreeSet<usize>,
}

impl UnrankedSyncLocksVisitor<'_> {
    fn is_unranked_fn_path(&self, path: &syn::Path) -> bool {
        let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        match segs.as_slice() {
            [a, b, c] if a == "rizzdb_sync" && b == "sync" => {
                UNRANKED_SYNC_FNS.contains(&c.as_str())
            }
            [a, b] if self.imports.sync_mods.contains(a) => UNRANKED_SYNC_FNS.contains(&b.as_str()),
            [a] => self.imports.fns.contains(a),
            _ => false,
        }
    }

    fn is_engine_mutex_path(&self, path: &syn::Path) -> bool {
        if self.allow_engine_mutex {
            return false;
        }
        let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        match segs.as_slice() {
            [a, b, c, ..] if a == "rizzdb_sync" && b == "sync" && c == "EngineMutex" => true,
            [a, b, ..] if self.imports.sync_mods.contains(a) && b == "EngineMutex" => true,
            [a, ..] if self.imports.engine_mutexes.contains(a) => true,
            _ => false,
        }
    }
}

impl<'ast> Visit<'ast> for UnrankedSyncLocksVisitor<'_> {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if skip_sync_lock_attrs(&node.attrs) {
            return;
        }
        visit::visit_item_mod(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if skip_sync_lock_attrs(&node.attrs) {
            return;
        }
        visit::visit_item_fn(self, node);
    }

    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        if skip_sync_lock_attrs(&node.attrs) {
            return;
        }
        visit::visit_item_impl(self, node);
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        if skip_sync_lock_attrs(&node.attrs) {
            return;
        }
        visit::visit_impl_item_fn(self, node);
    }

    fn visit_item_struct(&mut self, node: &'ast syn::ItemStruct) {
        if skip_sync_lock_attrs(&node.attrs) {
            return;
        }
        visit::visit_item_struct(self, node);
    }

    fn visit_field(&mut self, node: &'ast syn::Field) {
        if skip_sync_lock_attrs(&node.attrs) {
            return;
        }
        visit::visit_field(self, node);
    }

    fn visit_item_use(&mut self, _node: &'ast syn::ItemUse) {}

    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        if let syn::Expr::Path(ep) = node.func.as_ref()
            && ep.qself.is_none()
            && self.is_unranked_fn_path(&ep.path)
            && let Some(seg) = ep.path.segments.last()
        {
            self.hits.insert(seg.ident.span().start().line);
        }
        visit::visit_expr_call(self, node);
    }

    fn visit_type_path(&mut self, node: &'ast syn::TypePath) {
        if node.qself.is_none()
            && self.is_engine_mutex_path(&node.path)
            && let Some(seg) = node.path.segments.first()
        {
            self.hits.insert(seg.ident.span().start().line);
        }
        visit::visit_type_path(self, node);
    }

    fn visit_expr_path(&mut self, node: &'ast syn::ExprPath) {
        if node.qself.is_none()
            && self.is_engine_mutex_path(&node.path)
            && let Some(seg) = node.path.segments.first()
        {
            self.hits.insert(seg.ident.span().start().line);
        }
        visit::visit_expr_path(self, node);
    }
}

/// ADR-0019 (amended): production code outside `rizzdb-sync` must use typed ranked locks
/// (`RankedMutex`, `RankedEngineMutex`, `RankedRwLock`, `KeyedRanked*`) or `LockStats` instead
/// of direct unranked `rizzdb_sync::sync::{lock, engine_lock, read, write}` calls or raw
/// `EngineMutex` declarations.
pub(crate) fn unranked_sync_locks(src: &Source) -> Res<BTreeSet<usize>> {
    let file = parse_syn_file(src)?;
    let mut collector = SyncImportCollector {
        imports: SyncImports::default(),
    };
    collector.visit_file(&file);
    let allow_engine_mutex = ENGINE_MUTEX_ALLOW_FILES.contains(&src.rel.as_str());
    let mut visitor = UnrankedSyncLocksVisitor {
        imports: &collector.imports,
        allow_engine_mutex,
        hits: BTreeSet::new(),
    };
    visitor.visit_file(&file);
    Ok(visitor.hits)
}
