//! Workspace Rust symbol index and living-doc symbol validation for `cargo xtask check-disallowed`.
//!
//! 1. Validates qualified Rust symbol paths (`Type::member`, `Type::{a, b}`, `mod::item`) cited in
//!    `docs/internals/*.md` against a fail-closed `syn` symbol table built from workspace sources.
//! 2. Validates `#Symbol` / `#Type::member` anchors on `.rs` links in `broken_links` directly
//!    against the target source file's `syn` AST.

use super::{Res, Source, files, is_rust};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use syn::{Fields, ImplItem, Item, TraitItem, Type, UseTree};

/// External / standard-library / primitive prefixes excluded from workspace symbol verification.
const EXTERNAL_PREFIXES: &[&str] = &[
    // Rust primitives
    "bool",
    "char",
    "str",
    "i8",
    "i16",
    "i32",
    "i64",
    "i128",
    "isize",
    "u8",
    "u16",
    "u32",
    "u64",
    "u128",
    "usize",
    "f32",
    "f64",
    // Standard library & external crates
    "std",
    "core",
    "alloc",
    "clippy",
    "rustix",
    "zerocopy",
    "signal_hook",
    "low_level",
    "io_uring",
    "IoUring",
    "getrandom",
    "proptest",
    "loom",
    "shuttle",
    "kani",
    "serde",
    "toml",
    "ureq",
    "rustls",
    "rayon",
    "syn",
    "quote",
    "proc_macro2",
    "thread",
    "Layout",
    "ControlFlow",
    "Arc",
    "Box",
    "Vec",
    "Option",
    "Result",
    "String",
    "Pin",
    "Write",
    "ErrorKind",
    "UnixStream",
    "File",
    "Path",
    "PathBuf",
    "Mutex",
    "RwLock",
    "Ordering",
    "Duration",
    "Instant",
    "HashMap",
    "BTreeMap",
    "HashSet",
    "BTreeSet",
    "Cow",
    "Cell",
    "RefCell",
    "NonZeroU64",
    "NonZeroUsize",
    "AtomicBool",
    "AtomicU64",
    "AtomicUsize",
    "RoaringBitmap",
    "pg_catalog",
    "information_schema",
];

/// Symbols extracted from a single Rust source file (excluding `#[cfg(test)]` items).
#[derive(Default)]
pub(crate) struct FileSymbols {
    pub(crate) types: BTreeSet<String>,
    pub(crate) items: BTreeSet<String>,
    pub(crate) members: BTreeMap<String, BTreeSet<String>>,
    pub(crate) impl_traits: BTreeMap<String, BTreeSet<String>>,
    pub(crate) deref_targets: BTreeMap<String, BTreeSet<String>>,
    pub(crate) top_level: BTreeSet<String>,
    pub(crate) glob_reexports: BTreeSet<String>,
}

impl FileSymbols {
    pub(crate) fn parse_str(rel: &str, text: &str) -> Res<Self> {
        let ast = syn::parse_file(text)
            .map_err(|e| format!("{rel}: failed to parse Rust source for symbol index: {e}"))?;
        let mut out = Self::default();
        out.collect_items(&ast.items, true);
        Ok(out)
    }

    pub(crate) fn parse_path(path: &Path) -> Res<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("{}: failed to read file: {e}", path.display()))?;
        Self::parse_str(&path.display().to_string(), &text)
    }

    /// Checks whether `sym` matches a symbol defined directly in this `.rs` file.
    /// Supports `Type`, `fn_name`, `CONST`, `Variant`, `method`, `Owner::member`, and
    /// `<file_stem>::item` (e.g. `row_cursor::BATCH_BYTES` in `row_cursor.rs`).
    pub(crate) fn contains_symbol(&self, sym: &str, file_stem: Option<&str>) -> bool {
        if let Some((owner, member)) = sym.rsplit_once("::") {
            if self
                .members
                .get(owner)
                .is_some_and(|set| set.contains(member))
            {
                return true;
            }
            if file_stem == Some(owner)
                && (self.items.contains(member) || self.top_level.contains(member))
            {
                return true;
            }
            return false;
        }
        self.items.contains(sym) || self.members.values().any(|set| set.contains(sym))
    }

    fn collect_items(&mut self, items: &[Item], is_top: bool) {
        for item in items {
            if item_is_cfg_test(item) {
                continue;
            }
            match item {
                Item::Struct(s) => {
                    let name = s.ident.to_string();
                    self.types.insert(name.clone());
                    self.items.insert(name.clone());
                    if is_top {
                        self.top_level.insert(name.clone());
                    }
                    if let Fields::Named(fields) = &s.fields {
                        let entry = self.members.entry(name).or_default();
                        for f in &fields.named {
                            if let Some(ident) = &f.ident {
                                entry.insert(ident.to_string());
                            }
                        }
                    }
                }
                Item::Enum(e) => {
                    let name = e.ident.to_string();
                    self.types.insert(name.clone());
                    self.items.insert(name.clone());
                    if is_top {
                        self.top_level.insert(name.clone());
                    }
                    for v in &e.variants {
                        let vname = v.ident.to_string();
                        self.members
                            .entry(name.clone())
                            .or_default()
                            .insert(vname.clone());
                        if let Fields::Named(fields) = &v.fields {
                            let vkey = format!("{name}::{vname}");
                            let ventry = self.members.entry(vkey).or_default();
                            for f in &fields.named {
                                if let Some(ident) = &f.ident {
                                    ventry.insert(ident.to_string());
                                }
                            }
                        }
                    }
                }
                Item::Trait(t) => {
                    let name = t.ident.to_string();
                    self.types.insert(name.clone());
                    self.items.insert(name.clone());
                    if is_top {
                        self.top_level.insert(name.clone());
                    }
                    let entry = self.members.entry(name).or_default();
                    for ti in &t.items {
                        match ti {
                            TraitItem::Fn(f) => {
                                entry.insert(f.sig.ident.to_string());
                            }
                            TraitItem::Const(c) => {
                                entry.insert(c.ident.to_string());
                            }
                            TraitItem::Type(ty) => {
                                entry.insert(ty.ident.to_string());
                            }
                            _ => {}
                        }
                    }
                }
                Item::Type(ty) => {
                    let name = ty.ident.to_string();
                    self.types.insert(name.clone());
                    self.items.insert(name.clone());
                    if is_top {
                        self.top_level.insert(name);
                    }
                }
                Item::Union(u) => {
                    let name = u.ident.to_string();
                    self.types.insert(name.clone());
                    self.items.insert(name.clone());
                    if is_top {
                        self.top_level.insert(name);
                    }
                }
                Item::Fn(f) => {
                    let name = f.sig.ident.to_string();
                    self.items.insert(name.clone());
                    if is_top {
                        self.top_level.insert(name);
                    }
                }
                Item::Const(c) => {
                    let name = c.ident.to_string();
                    self.items.insert(name.clone());
                    if is_top {
                        self.top_level.insert(name);
                    }
                }
                Item::Static(s) => {
                    let name = s.ident.to_string();
                    self.items.insert(name.clone());
                    if is_top {
                        self.top_level.insert(name);
                    }
                }
                Item::Macro(m) => {
                    if let Some(ident) = &m.ident {
                        let name = ident.to_string();
                        self.items.insert(name.clone());
                        if is_top {
                            self.top_level.insert(name);
                        }
                    }
                }
                Item::Impl(imp) => {
                    if let Some(owner) = type_head_ident(&imp.self_ty) {
                        let mut is_deref = false;
                        if let Some((_, path, _)) = &imp.trait_
                            && let Some(tr) = path.segments.last()
                        {
                            let tr_name = tr.ident.to_string();
                            is_deref = tr_name == "Deref";
                            self.impl_traits
                                .entry(owner.clone())
                                .or_default()
                                .insert(tr_name);
                        }
                        let entry = self.members.entry(owner.clone()).or_default();
                        for ii in &imp.items {
                            match ii {
                                ImplItem::Fn(f) => {
                                    entry.insert(f.sig.ident.to_string());
                                }
                                ImplItem::Const(c) => {
                                    entry.insert(c.ident.to_string());
                                }
                                ImplItem::Type(ty) => {
                                    entry.insert(ty.ident.to_string());
                                    if is_deref
                                        && ty.ident == "Target"
                                        && let Some(target) = type_head_ident(&ty.ty)
                                    {
                                        self.deref_targets
                                            .entry(owner.clone())
                                            .or_default()
                                            .insert(target);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Item::Mod(m) => {
                    let mname = m.ident.to_string();
                    self.types.insert(mname.clone());
                    self.items.insert(mname.clone());
                    if is_top {
                        self.top_level.insert(mname.clone());
                    }
                    if let Some((_, inner)) = &m.content {
                        let mut sub = Self::default();
                        sub.collect_items(inner, true);
                        self.members
                            .entry(mname)
                            .or_default()
                            .extend(sub.top_level.iter().cloned());
                        self.merge(sub);
                    }
                }
                Item::Use(u) if is_top && !matches!(u.vis, syn::Visibility::Inherited) => {
                    collect_use_leaves(
                        &u.tree,
                        None,
                        &mut self.top_level,
                        &mut self.glob_reexports,
                    );
                }
                _ => {}
            }
        }
    }

    fn merge(&mut self, other: Self) {
        self.types.extend(other.types);
        self.items.extend(other.items);
        for (k, vs) in other.members {
            self.members.entry(k).or_default().extend(vs);
        }
        for (k, vs) in other.impl_traits {
            self.impl_traits.entry(k).or_default().extend(vs);
        }
        for (k, vs) in other.deref_targets {
            self.deref_targets.entry(k).or_default().extend(vs);
        }
    }
}

/// Aggregated symbol table across all workspace Rust source trees.
#[derive(Default)]
pub(crate) struct WorkspaceSymbols {
    types: BTreeSet<String>,
    members: BTreeMap<String, BTreeSet<String>>,
    impl_traits: BTreeMap<String, BTreeSet<String>>,
    deref_targets: BTreeMap<String, BTreeSet<String>>,
    file_cache: HashMap<PathBuf, FileSymbols>,
}

impl WorkspaceSymbols {
    pub(crate) fn build(root: &Path) -> Res<Self> {
        let mut dirs = Vec::new();
        for group in ["crates", "tests", "demo", "tools"] {
            let base = root.join(group);
            if !base.is_dir() {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&base) else {
                continue;
            };
            for entry in entries.flatten() {
                let src = entry.path().join("src");
                if src.is_dir() {
                    dirs.push(src);
                }
            }
        }
        dirs.sort();
        let paths = files(&dirs, &is_rust)?;
        let mut ws = Self::default();
        let mut glob_edges: Vec<(String, String)> = Vec::new();
        for path in paths {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("{rel}: failed to read file: {e}"))?;
            let fsyms = FileSymbols::parse_str(&rel, &text)?;

            // Attach top-level items to the enclosing file/directory/crate module name.
            if let Some(mod_name) = module_name_for_path(root, &path) {
                ws.types.insert(mod_name.clone());
                ws.members
                    .entry(mod_name.clone())
                    .or_default()
                    .extend(fsyms.top_level.iter().cloned());
                for src_mod in &fsyms.glob_reexports {
                    glob_edges.push((mod_name.clone(), src_mod.clone()));
                }
            }
            ws.types.extend(fsyms.types.iter().cloned());
            for (k, vs) in &fsyms.members {
                ws.members
                    .entry(k.clone())
                    .or_default()
                    .extend(vs.iter().cloned());
            }
            for (k, vs) in &fsyms.impl_traits {
                ws.impl_traits
                    .entry(k.clone())
                    .or_default()
                    .extend(vs.iter().cloned());
            }
            for (k, vs) in &fsyms.deref_targets {
                ws.deref_targets
                    .entry(k.clone())
                    .or_default()
                    .extend(vs.iter().cloned());
            }
            let key = path.canonicalize().unwrap_or(path);
            ws.file_cache.insert(key, fsyms);
        }
        // Propagate `pub use child::*;` re-exports to enclosing modules.
        for _ in 0..2 {
            for (dst_mod, src_mod) in &glob_edges {
                if let Some(items) = ws.members.get(src_mod).cloned() {
                    ws.members.entry(dst_mod.clone()).or_default().extend(items);
                }
            }
        }
        Ok(ws)
    }

    pub(crate) fn check_rs_symbol(&mut self, target_path: &Path, sym: &str) -> Res<bool> {
        let stem = target_path
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| {
                if s == "mod" {
                    target_path.parent()?.file_name()?.to_str()
                } else {
                    Some(s)
                }
            });
        let key = target_path
            .canonicalize()
            .unwrap_or_else(|_| target_path.to_path_buf());
        if let Some(syms) = self.file_cache.get(&key) {
            return Ok(syms.contains_symbol(sym, stem));
        }
        let syms = FileSymbols::parse_path(target_path)?;
        let found = syms.contains_symbol(sym, stem);
        self.file_cache.insert(key, syms);
        Ok(found)
    }

    pub(crate) fn has_qualified_path(&self, segments: &[&str]) -> bool {
        match segments {
            [owner, member] => self.owner_has_member(owner, member, 0),
            [first, rest @ ..] if segments.len() >= 3 => {
                // Case 1: Enum::Variant::field (e.g. `StatementKind::Sql::cached_desc`)
                let n = segments.len();
                let vkey = format!("{}::{}", segments[n - 3], segments[n - 2]);
                if self
                    .members
                    .get(&vkey)
                    .is_some_and(|set| set.contains(segments[n - 1]))
                {
                    return true;
                }
                // Case 2: crate_or_mod::...::Owner::member
                self.types.contains(*first) && self.has_qualified_path(rest)
            }
            _ => false,
        }
    }

    fn owner_has_member(&self, owner: &str, member: &str, depth: usize) -> bool {
        if depth > 4 {
            return false;
        }
        if self
            .members
            .get(owner)
            .is_some_and(|set| set.contains(member))
        {
            return true;
        }
        if let Some(traits) = self.impl_traits.get(owner) {
            for tr in traits {
                if self.members.get(tr).is_some_and(|set| set.contains(member)) {
                    return true;
                }
            }
        }
        if let Some(targets) = self.deref_targets.get(owner) {
            for target in targets {
                if self.owner_has_member(target, member, depth + 1) {
                    return true;
                }
            }
        }
        false
    }
}

/// Reports qualified Rust symbol references (`Type::member`, `Type::{a, b}`, `mod::item`) in
/// living specifications (`docs/internals/*.md`) that do not exist in the workspace `syn` index.
pub(crate) fn unverified_symbol_refs(src: &Source, syms: &WorkspaceSymbols) -> Vec<String> {
    let mut bad = Vec::new();
    let mut in_fence = false;
    for (idx, line) in src.lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || trimmed.starts_with('#') {
            continue;
        }
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'`'
                && let Some(rel_end) = line[i + 1..].find('`')
            {
                let inner = &line[i + 1..i + 1 + rel_end];
                for path in extract_qualified_paths(inner) {
                    let segs: Vec<&str> = path.split("::").collect();
                    if segs.len() < 2 {
                        continue;
                    }
                    if EXTERNAL_PREFIXES.contains(&segs[0]) {
                        continue;
                    }
                    if !syms.has_qualified_path(&segs) {
                        bad.push(format!(
                            "{}:{}: unverified symbol `{path}` (not found in workspace Rust AST)",
                            src.rel,
                            idx + 1
                        ));
                    }
                }
                i = i + 1 + rel_end + 1;
                continue;
            }
            i += 1;
        }
    }
    bad
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_valid_ident(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && is_ident_start(b[0]) && b.iter().all(|&c| is_ident_cont(c))
}

/// Extracts qualified Rust paths (`A::B`, `A::B::C`, and brace-expanded `A::{B, C}`) from an
/// inline Markdown code span. Skips SQL casts like `::numeric` (no leading identifier) and
/// generic turbofish (`foo::<T>`) / path-like strings with `/`.
fn extract_qualified_paths(code: &str) -> Vec<String> {
    if code.contains('/') {
        return Vec::new();
    }
    let bytes = code.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if !is_ident_start(bytes[i]) {
            i += 1;
            continue;
        }
        // Reject identifiers immediately preceded by `:` (SQL `::type`) or `.` (field access).
        if i > 0 && matches!(bytes[i - 1], b':' | b'.') {
            while i < bytes.len() && is_ident_cont(bytes[i]) {
                i += 1;
            }
            continue;
        }
        let start = i;
        let mut segments = Vec::new();
        loop {
            let seg_start = i;
            while i < bytes.len() && is_ident_cont(bytes[i]) {
                i += 1;
            }
            segments.push(&code[seg_start..i]);
            if bytes.get(i..i + 2) != Some(b"::") {
                break;
            }
            // Brace group `Prefix::{a, b, c}` (tracking nested `{}`/`()` so struct fields like
            // `FileKey::{Typed { id, kind }, Named(Arc<str>)}` only extract `Typed` and `Named`).
            if bytes.get(i + 2) == Some(&b'{') {
                let mut depth = 1usize;
                let mut k = i + 3;
                while k < bytes.len() && depth > 0 {
                    match bytes[k] {
                        b'{' | b'(' => depth += 1,
                        b'}' | b')' => depth -= 1,
                        _ => {}
                    }
                    if depth > 0 {
                        k += 1;
                    }
                }
                if depth == 0 {
                    let body = &code[i + 3..k];
                    let prefix = segments.join("::");
                    for part in split_top_level_commas(body) {
                        let item = part.trim();
                        if is_valid_ident(item) {
                            out.push(format!("{prefix}::{item}"));
                        } else if let Some((head, _)) = item.split_once(['(', '{', ' '])
                            && is_valid_ident(head.trim())
                        {
                            out.push(format!("{prefix}::{}", head.trim()));
                        }
                    }
                    i = k + 1;
                    segments.clear();
                    break;
                }
                break;
            }
            // Turbofish `foo::<T>` stops before `::<`
            if bytes.get(i + 2) == Some(&b'<') {
                break;
            }
            if bytes.get(i + 2).is_some_and(|&b| is_ident_start(b)) {
                i += 2;
            } else {
                break;
            }
        }
        if segments.len() >= 2 {
            // Skip `crate::...` or `self::...` or `super::...` relative paths.
            if !matches!(segments[0], "crate" | "self" | "super") {
                out.push(segments.join("::"));
            }
        }
        if i == start {
            i += 1;
        }
    }
    out
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (idx, b) in s.bytes().enumerate() {
        match b {
            b'{' | b'(' | b'<' | b'[' => depth += 1,
            b'}' | b')' | b'>' | b']' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                parts.push(&s[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

fn item_is_cfg_test(item: &Item) -> bool {
    let attrs = match item {
        Item::Const(i) => &i.attrs,
        Item::Enum(i) => &i.attrs,
        Item::Fn(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Struct(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        Item::Type(i) => &i.attrs,
        Item::Union(i) => &i.attrs,
        Item::Use(i) => &i.attrs,
        _ => return false,
    };
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("cfg") {
            return false;
        }
        let mut is_test = false;
        let _ = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("test") {
                is_test = true;
            }
            Ok(())
        });
        is_test
    })
}

fn type_head_ident(ty: &Type) -> Option<String> {
    match ty {
        Type::Path(tp) => tp.path.segments.last().map(|s| s.ident.to_string()),
        Type::Group(g) => type_head_ident(&g.elem),
        Type::Paren(p) => type_head_ident(&p.elem),
        _ => None,
    }
}

fn collect_use_leaves(
    tree: &UseTree,
    last_mod: Option<&str>,
    out: &mut BTreeSet<String>,
    globs: &mut BTreeSet<String>,
) {
    match tree {
        UseTree::Path(p) => {
            let seg = p.ident.to_string();
            collect_use_leaves(&p.tree, Some(&seg), out, globs);
        }
        UseTree::Name(n) => {
            out.insert(n.ident.to_string());
        }
        UseTree::Rename(r) => {
            out.insert(r.rename.to_string());
        }
        UseTree::Group(g) => {
            for item in &g.items {
                collect_use_leaves(item, last_mod, out, globs);
            }
        }
        UseTree::Glob(_) => {
            if let Some(m) = last_mod
                && !matches!(m, "crate" | "self" | "super")
            {
                globs.insert(m.to_owned());
            }
        }
    }
}

fn module_name_for_path(root: &Path, path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    if stem == "lib" || stem == "main" {
        // `crates/<crate-name>/src/lib.rs` -> `<crate_name>`
        let crate_dir = path.parent()?.parent()?.file_name()?.to_str()?;
        return Some(crate_dir.replace('-', "_"));
    }
    if stem == "mod" {
        let dir = path.parent()?.file_name()?.to_str()?;
        if path.parent()?.strip_prefix(root).is_ok() {
            return Some(dir.to_owned());
        }
    }
    Some(stem.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_types_variants_fields_traits_and_anchors() {
        let code = "\
pub enum Status {
    Active,
    Failed { reason: String },
}
pub struct Engine {
    pub limit: usize,
}
pub trait Vfs {
    fn read_at(&self);
}
impl Vfs for Engine {
    fn read_at(&self) {}
}
impl Engine {
    pub const MAX_SIZE: usize = 64;
    pub fn open() {}
}
#[cfg(test)]
mod tests {
    pub struct OnlyInTests;
    impl OnlyInTests { pub fn hidden() {} }
}
";
        let syms = FileSymbols::parse_str("test.rs", code).unwrap();
        assert!(syms.contains_symbol("Status", Some("test")));
        assert!(syms.contains_symbol("Status::Active", Some("test")));
        assert!(syms.contains_symbol("Status::Failed", Some("test")));
        assert!(syms.contains_symbol("Status::Failed::reason", Some("test")));
        assert!(syms.contains_symbol("Engine", Some("test")));
        assert!(syms.contains_symbol("Engine::limit", Some("test")));
        assert!(syms.contains_symbol("Engine::MAX_SIZE", Some("test")));
        assert!(syms.contains_symbol("Engine::open", Some("test")));
        assert!(syms.contains_symbol("Engine::read_at", Some("test")));
        assert!(syms.contains_symbol("test::Engine", Some("test")));
        assert!(!syms.contains_symbol("OnlyInTests", Some("test")));
        assert!(!syms.contains_symbol("Engine::missing", Some("test")));
    }

    #[test]
    fn unverified_symbol_refs_checks_qualified_and_brace_paths() {
        let code = "\
pub enum Kind { Alpha, Beta { id: u64, kind: u8 } }
pub struct Inner;
impl Inner {
    pub fn sync() {}
}
pub struct Svc;
impl std::ops::Deref for Svc {
    type Target = Inner;
    fn deref(&self) -> &Inner { unimplemented!() }
}
impl Svc {
    pub fn start() {}
    pub fn stop() {}
}
";
        let fsyms = FileSymbols::parse_str("svc.rs", code).unwrap();
        let mut ws = WorkspaceSymbols::default();
        ws.types.extend(fsyms.types);
        ws.members.extend(fsyms.members);
        ws.impl_traits.extend(fsyms.impl_traits);
        ws.deref_targets.extend(fsyms.deref_targets);

        let doc = Source::from_text(
            "docs/internals/sample.md",
            "\
# Heading `Fake::Ignored`
Valid: `Kind::Alpha`, `Kind::{Alpha, Beta { id, kind }}`, `Svc::{start, stop}`, `Svc::sync`,
`std::fs::File`, `u32::MAX`, `Arc::new`, SQL `::numeric`.
```rust
NotChecked::InFence
```
Invalid: `Kind::Gamma` and `Svc::{start, bogus}` and `Ghost::run`.
",
        );
        let errs = unverified_symbol_refs(&doc, &ws);
        assert_eq!(errs.len(), 3, "unexpected errs: {errs:#?}");
        assert!(errs[0].contains("`Kind::Gamma`"));
        assert!(errs[1].contains("`Svc::bogus`"));
        assert!(errs[2].contains("`Ghost::run`"));
    }
}
