//! Static memory-accounting enforcement rules (`ADR-0113`).
//!
//! 1. [`memory_method_bans`]: forbids `MemoryManager::unlimited` and `QueryMemoryPool::new` in
//!    production code, and requires an explicit `// mem-mandatory: <reason>` marker on
//!    `reserve_mandatory`, `grow_mandatory`, and `resize_mandatory` calls.
//! 2. [`byte_estimator_wildcards`]: forbids `_ =>` wildcard match arms inside integer-returning
//!    `*_bytes` / `approx_bytes` functions in `rizzdb-core` and `rizzdb-index` so adding a new
//!    enum variant cannot silently default to `0 B`.
//! 3. [`untracked_struct_collections`]: requires production `struct` fields of type `Vec`,
//!    `HashMap`, `BTreeMap`, `VecDeque`, `HashSet`, or `BTreeSet` across core data-path crates to
//!    use `Tracked*`/`Accounting*` wrappers or carry an explicit `// mem-bounded: <reason>`
//!    justification marker.

use std::collections::{BTreeMap, BTreeSet};

use proc_macro2::Span;
use syn::visit::{self, Visit};

use crate::tokens::{Kind, Tok, direct, path_sep, test_only};

use super::safety_rules::testing_only;
use super::{Res, Source, marked, walk};

const MANDATORY_METHODS: [&str; 3] = ["reserve_mandatory", "grow_mandatory", "resize_mandatory"];

const RAW_COLLECTION_TYPES: [&str; 8] = [
    "Vec", "HashMap", "BTreeMap", "VecDeque", "HashSet", "BTreeSet", "FxMap", "FxSet",
];

/// Fail-closed `syn` parser shared by AST-based rules (`ADR-0119`).
pub(crate) fn parse_syn_file(src: &Source) -> Res<syn::File> {
    let text = src.lines.join("\n");
    syn::parse_file(&text).map_err(|e| format!("{}: syn parse error: {e}", src.rel))
}

fn statement_start(t: &[Tok], i: usize) -> usize {
    (0..i)
        .rev()
        .find(|&k| t[k].is_punct(';') || t[k].opens('{').is_some() || t[k].kind == Kind::Close('}'))
        .map_or(t[i].line, |k| t[k + 1].line)
}

/// `ADR-0113`: forbids `MemoryManager::unlimited` and `QueryMemoryPool::new` outside test/testing
/// code, and requires a `// mem-mandatory: <reason>` marker on `reserve_mandatory`,
/// `grow_mandatory`, and `resize_mandatory` calls.
pub(crate) fn memory_method_bans(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let mut unconditional = BTreeSet::new();
    let mut mandatory = BTreeSet::new();
    let mut starts: BTreeMap<usize, usize> = BTreeMap::new();

    walk(t, src.all(), &(), &mut |item, ()| {
        if test_only(t, item) || testing_only(t, item) {
            return None;
        }
        let body = direct(t, item.body.clone());
        for &i in &body {
            // `MemoryManager::unlimited`, `MemoryManager::new`, or `QueryMemoryPool::new`.
            if i + 3 < t.len() && path_sep(t, i + 1) {
                if t[i].is_ident("MemoryManager")
                    && (t[i + 3].is_ident("unlimited") || t[i + 3].is_ident("new"))
                {
                    unconditional.insert(t[i + 3].line);
                }
                if t[i].is_ident("QueryMemoryPool") && t[i + 3].is_ident("new") {
                    unconditional.insert(t[i + 3].line);
                }
            }
            // `.reserve_mandatory(...)`, `.grow_mandatory(...)`, `.resize_mandatory(...)`
            if i + 2 < t.len()
                && t[i].is_punct('.')
                && t[i + 1]
                    .ident()
                    .is_some_and(|id| MANDATORY_METHODS.contains(&id))
                && t[i + 2].opens('(').is_some()
            {
                let line = t[i + 1].line;
                mandatory.insert(line);
                starts.entry(line).or_insert_with(|| statement_start(t, i));
            }
            // Associated call form: `::reserve_mandatory(...)` etc.
            if i + 3 < t.len()
                && path_sep(t, i)
                && t[i + 2]
                    .ident()
                    .is_some_and(|id| MANDATORY_METHODS.contains(&id))
                && t[i + 3].opens('(').is_some()
            {
                let line = t[i + 2].line;
                mandatory.insert(line);
                starts.entry(line).or_insert_with(|| statement_start(t, i));
            }
        }
        Some(())
    });

    let marker = "// mem-mandatory:";
    for &l in &mandatory {
        let start = starts.get(&l).copied().unwrap_or(l);
        let in_stmt = (start..l).any(|k| {
            src.lines
                .get(k - 1)
                .is_some_and(|text| text.contains(marker))
        });
        if !(marked(src, l, marker, &mandatory)
            || in_stmt
            || marked(src, start, marker, &mandatory))
        {
            unconditional.insert(l);
        }
    }
    unconditional
}

/// Returns `true` if `attrs` contains a `#[cfg(test)]` or `#[cfg(feature = "testing")]` gate.
pub(super) fn is_test_or_testing_attr(attrs: &[syn::Attribute]) -> bool {
    for attr in attrs {
        if !attr.path().is_ident("cfg") {
            continue;
        }
        let tokens = attr
            .meta
            .require_list()
            .map(|l| l.tokens.to_string())
            .unwrap_or_default();
        let compact: String = tokens.chars().filter(|c| !c.is_whitespace()).collect();
        if compact == "test"
            || compact == "kani"
            || compact == "feature=\"testing\""
            || (compact.contains("test") && !compact.contains("not(test)"))
            || (compact.contains("feature=\"testing\"")
                && !compact.contains("not(feature=\"testing\")"))
        {
            return true;
        }
    }
    false
}

/// Checks whether a line (or the contiguous comment/attribute header immediately above `item_line`)
/// contains `marker`.
fn has_header_marker(src: &Source, item_line: usize, marker: &str) -> bool {
    if item_line == 0 || item_line > src.lines.len() {
        return false;
    }
    if src.lines[item_line - 1].contains(marker) {
        return true;
    }
    let mut cur = item_line.saturating_sub(1);
    while cur >= 1 {
        let line = src.lines[cur - 1].trim();
        if line.contains(marker) {
            return true;
        }
        // Keep climbing through comments and attributes attached to this item/field.
        if line.starts_with("//") || line.starts_with("#[") || line.is_empty() {
            // Stop at blank lines so an unrelated comment from an earlier item is never inherited.
            if line.is_empty() {
                break;
            }
            cur -= 1;
            continue;
        }
        break;
    }
    false
}

fn returns_byte_count(output: &syn::ReturnType) -> bool {
    let syn::ReturnType::Type(_, ty) = output else {
        return false;
    };
    let syn::Type::Path(tp) = ty.as_ref() else {
        return false;
    };
    tp.path.segments.last().is_some_and(|seg| {
        matches!(
            seg.ident.to_string().as_str(),
            "usize" | "u64" | "u32" | "i64" | "isize"
        )
    })
}

fn is_byte_estimator_fn(sig: &syn::Signature) -> bool {
    let name = sig.ident.to_string();
    (name == "approx_bytes" || name.ends_with("_bytes")) && returns_byte_count(&sig.output)
}

fn pat_has_wildcard(pat: &syn::Pat) -> Option<Span> {
    match pat {
        syn::Pat::Wild(w) => Some(w.underscore_token.span),
        syn::Pat::Or(or) => or.cases.iter().find_map(pat_has_wildcard),
        syn::Pat::Reference(r) => pat_has_wildcard(&r.pat),
        syn::Pat::Paren(p) => pat_has_wildcard(&p.pat),
        syn::Pat::Ident(pi) if pi.subpat.is_none() => {
            // A bare lowercase/underscore identifier at arm top-level (e.g., `other => 0`) acts as
            // a catch-all wildcard, whereas uppercase identifiers are unit variants or constants
            // (e.g., `None`, `MAX_LEN`).
            let name = pi.ident.to_string();
            let first = name.chars().next()?;
            if first == '_' || first.is_ascii_lowercase() {
                Some(pi.ident.span())
            } else {
                None
            }
        }
        _ => None,
    }
}

struct WildcardVisitor {
    in_estimator: bool,
    hits: BTreeSet<usize>,
}

impl<'ast> Visit<'ast> for WildcardVisitor {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_item_mod(self, node);
    }

    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_item_impl(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        let prev = self.in_estimator;
        self.in_estimator = is_byte_estimator_fn(&node.sig);
        visit::visit_item_fn(self, node);
        self.in_estimator = prev;
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        let prev = self.in_estimator;
        self.in_estimator = is_byte_estimator_fn(&node.sig);
        visit::visit_impl_item_fn(self, node);
        self.in_estimator = prev;
    }

    fn visit_arm(&mut self, node: &'ast syn::Arm) {
        if self.in_estimator
            && let Some(span) = pat_has_wildcard(&node.pat)
        {
            self.hits.insert(span.start().line);
        }
        visit::visit_arm(self, node);
    }
}

/// `ADR-0113` / `ADR-0119`: forbids `_ =>` and catch-all ident (`other => 0`) match arms inside
/// integer-returning `*_bytes` / `approx_bytes` functions so new enum variants cannot silently
/// default to `0 B`. Fails closed on `syn` parse errors.
pub(crate) fn byte_estimator_wildcards(src: &Source) -> Res<BTreeSet<usize>> {
    let file = parse_syn_file(src)?;
    let mut visitor = WildcardVisitor {
        in_estimator: false,
        hits: BTreeSet::new(),
    };
    visitor.visit_file(&file);
    Ok(visitor.hits)
}

/// Returns `Some(span)` if `ty` contains an untracked standard heap collection (`Vec`, `HashMap`,
/// `BTreeMap`, `VecDeque`, `HashSet`, `BTreeSet`). Allows `Vec<T, AccountingAlloc>` (2-arg
/// allocator-parameterized `Vec`) as well as `TrackedVec`/`AccountingVec`/`TrackedBuf`/etc.
fn raw_collection_span(ty: &syn::Type) -> Option<Span> {
    match ty {
        syn::Type::Path(tp) => {
            for seg in &tp.path.segments {
                let name = seg.ident.to_string();
                if RAW_COLLECTION_TYPES.contains(&name.as_str()) {
                    // Allow `Vec<T, Alloc>` when explicitly parameterized with a custom allocator.
                    if name == "Vec"
                        && let syn::PathArguments::AngleBracketed(args) = &seg.arguments
                        && args.args.len() >= 2
                    {
                        // Still inspect element type `T` for nested untracked collections.
                        if let Some(syn::GenericArgument::Type(inner)) = args.args.first() {
                            return raw_collection_span(inner);
                        }
                        return None;
                    }
                    return Some(seg.ident.span());
                }
                if let syn::PathArguments::AngleBracketed(args) = &seg.arguments {
                    for arg in &args.args {
                        if let syn::GenericArgument::Type(inner) = arg
                            && let Some(span) = raw_collection_span(inner)
                        {
                            return Some(span);
                        }
                    }
                }
            }
            None
        }
        syn::Type::Array(a) => raw_collection_span(&a.elem),
        syn::Type::Group(g) => raw_collection_span(&g.elem),
        syn::Type::Paren(p) => raw_collection_span(&p.elem),
        syn::Type::Reference(_) => None,
        syn::Type::Slice(s) => raw_collection_span(&s.elem),
        syn::Type::Tuple(t) => t.elems.iter().find_map(raw_collection_span),
        _ => None,
    }
}

struct StructCollectionVisitor<'a> {
    src: &'a Source,
    hits: BTreeSet<usize>,
}

impl StructCollectionVisitor<'_> {
    fn check_fields(&mut self, fields: &syn::Fields) {
        for field in fields {
            let Some(ty_span) = raw_collection_span(&field.ty) else {
                continue;
            };
            let ty_line = ty_span.start().line;
            let field_line = field
                .ident
                .as_ref()
                .map_or(ty_line, |id| id.span().start().line);
            let field_first_attr = field
                .attrs
                .first()
                .map_or(field_line, |a| a.pound_token.span.start().line);
            if has_header_marker(self.src, field_line, "// mem-bounded:")
                || has_header_marker(self.src, field_first_attr, "// mem-bounded:")
                || has_header_marker(self.src, ty_line, "// mem-bounded:")
            {
                continue;
            }
            self.hits.insert(field_line);
        }
    }
}

impl<'ast> Visit<'ast> for StructCollectionVisitor<'_> {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_item_mod(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_item_fn(self, node);
    }

    fn visit_item_struct(&mut self, node: &'ast syn::ItemStruct) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        let struct_line = node.struct_token.span.start().line;
        let first_attr_line = node
            .attrs
            .first()
            .map_or(struct_line, |a| a.pound_token.span.start().line);
        if has_header_marker(self.src, struct_line, "// mem-bounded:")
            || has_header_marker(self.src, first_attr_line, "// mem-bounded:")
        {
            return;
        }
        self.check_fields(&node.fields);
    }

    fn visit_item_enum(&mut self, node: &'ast syn::ItemEnum) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        let enum_line = node.enum_token.span.start().line;
        let first_attr_line = node
            .attrs
            .first()
            .map_or(enum_line, |a| a.pound_token.span.start().line);
        if has_header_marker(self.src, enum_line, "// mem-bounded:")
            || has_header_marker(self.src, first_attr_line, "// mem-bounded:")
        {
            return;
        }
        for variant in &node.variants {
            let var_line = variant.ident.span().start().line;
            let var_first_attr = variant
                .attrs
                .first()
                .map_or(var_line, |a| a.pound_token.span.start().line);
            if has_header_marker(self.src, var_line, "// mem-bounded:")
                || has_header_marker(self.src, var_first_attr, "// mem-bounded:")
            {
                continue;
            }
            self.check_fields(&variant.fields);
        }
    }
}

/// `ADR-0113` / `ADR-0119`: requires production `struct` and `enum` fields of raw `std`/`Fx*`
/// collection types in data-path crates to use `Tracked*`/`Accounting*` wrappers or carry an
/// explicit `// mem-bounded: <reason>` marker. Fails closed on `syn` parse errors.
pub(crate) fn untracked_struct_collections(src: &Source) -> Res<BTreeSet<usize>> {
    let file = parse_syn_file(src)?;
    let mut visitor = StructCollectionVisitor {
        src,
        hits: BTreeSet::new(),
    };
    visitor.visit_file(&file);
    Ok(visitor.hits)
}

const WITH_CAPACITY_TYPES: [&str; 4] = ["Vec", "VecDeque", "HashMap", "FxMap"];

fn is_upper_const_ident(ident: &syn::Ident) -> bool {
    let s = ident.to_string();
    !s.is_empty()
        && s.chars().any(|c| c.is_ascii_uppercase())
        && s.chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

fn is_const_cap_expr(expr: &syn::Expr) -> bool {
    match expr {
        syn::Expr::Lit(l) => matches!(l.lit, syn::Lit::Int(_)),
        syn::Expr::Path(p) => p
            .path
            .segments
            .last()
            .is_some_and(|s| is_upper_const_ident(&s.ident)),
        syn::Expr::Paren(p) => is_const_cap_expr(&p.expr),
        syn::Expr::Group(g) => is_const_cap_expr(&g.expr),
        syn::Expr::Unary(u) => is_const_cap_expr(&u.expr),
        syn::Expr::Cast(c) => is_const_cap_expr(&c.expr),
        syn::Expr::Binary(b) => is_const_cap_expr(&b.left) && is_const_cap_expr(&b.right),
        _ => false,
    }
}

fn has_min_clamp(expr: &syn::Expr) -> bool {
    match expr {
        syn::Expr::MethodCall(m) => {
            m.method == "min"
                || m.method == "clamp"
                || has_min_clamp(&m.receiver)
                || m.args.iter().any(has_min_clamp)
        }
        syn::Expr::Paren(p) => has_min_clamp(&p.expr),
        syn::Expr::Group(g) => has_min_clamp(&g.expr),
        syn::Expr::Call(c) => {
            if let syn::Expr::Path(p) = c.func.as_ref()
                && p.path.segments.last().is_some_and(|s| s.ident == "min")
            {
                return true;
            }
            false
        }
        _ => false,
    }
}

fn small_int_lit(expr: &syn::Expr) -> bool {
    match expr {
        syn::Expr::Lit(l) => match &l.lit {
            syn::Lit::Int(i) => i.base10_parse::<usize>().is_ok_and(|v| v <= 16),
            _ => false,
        },
        syn::Expr::Paren(p) => small_int_lit(&p.expr),
        syn::Expr::Group(g) => small_int_lit(&g.expr),
        _ => false,
    }
}

/// Returns `true` if `expr` is bounded linearly by `.len()` of already-resident in-memory
/// collections (allowing at most a small constant factor <= 16, or additive/divisive ops).
fn is_resident_len_expr(expr: &syn::Expr, bounded_vars: &BTreeSet<String>) -> bool {
    match expr {
        syn::Expr::MethodCall(m) if m.method == "len" && m.args.is_empty() => true,
        syn::Expr::Path(p) => p
            .path
            .get_ident()
            .is_some_and(|id| bounded_vars.contains(&id.to_string())),
        syn::Expr::Paren(p) => is_resident_len_expr(&p.expr, bounded_vars),
        syn::Expr::Group(g) => is_resident_len_expr(&g.expr, bounded_vars),
        syn::Expr::Binary(b)
            if matches!(
                b.op,
                syn::BinOp::Add(_) | syn::BinOp::Sub(_) | syn::BinOp::Div(_)
            ) =>
        {
            (is_resident_len_expr(&b.left, bounded_vars) || is_const_cap_expr(&b.left))
                && (is_resident_len_expr(&b.right, bounded_vars) || is_const_cap_expr(&b.right))
        }
        syn::Expr::Binary(b) if matches!(b.op, syn::BinOp::Mul(_)) => {
            (is_resident_len_expr(&b.left, bounded_vars) && small_int_lit(&b.right))
                || (small_int_lit(&b.left) && is_resident_len_expr(&b.right, bounded_vars))
        }
        syn::Expr::MethodCall(m)
            if matches!(
                m.method.to_string().as_str(),
                "saturating_add" | "saturating_sub" | "div_ceil" | "max"
            ) =>
        {
            (is_resident_len_expr(&m.receiver, bounded_vars) || is_const_cap_expr(&m.receiver))
                && m.args
                    .iter()
                    .all(|a| is_resident_len_expr(a, bounded_vars) || is_const_cap_expr(a))
        }
        _ => false,
    }
}

fn is_bounded_cap_expr(expr: &syn::Expr, bounded_vars: &BTreeSet<String>) -> bool {
    is_const_cap_expr(expr) || has_min_clamp(expr) || is_resident_len_expr(expr, bounded_vars)
}

struct WithCapacityVisitor<'a> {
    src: &'a Source,
    bounded_vars: BTreeSet<String>,
    hits: BTreeSet<usize>,
}

impl<'ast> Visit<'ast> for WithCapacityVisitor<'_> {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_item_mod(self, node);
    }

    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_item_impl(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        let saved = std::mem::take(&mut self.bounded_vars);
        visit::visit_item_fn(self, node);
        self.bounded_vars = saved;
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        let saved = std::mem::take(&mut self.bounded_vars);
        visit::visit_impl_item_fn(self, node);
        self.bounded_vars = saved;
    }

    fn visit_local(&mut self, node: &'ast syn::Local) {
        visit::visit_local(self, node);
        let ident = match &node.pat {
            syn::Pat::Ident(pi) if pi.mutability.is_none() => Some(pi.ident.to_string()),
            syn::Pat::Type(pt) => match pt.pat.as_ref() {
                syn::Pat::Ident(pi) if pi.mutability.is_none() => Some(pi.ident.to_string()),
                _ => None,
            },
            _ => None,
        };
        if let Some(name) = ident {
            if let Some(init) = &node.init
                && is_bounded_cap_expr(&init.expr, &self.bounded_vars)
            {
                self.bounded_vars.insert(name);
            } else {
                self.bounded_vars.remove(&name);
            }
        }
    }

    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        if let syn::Expr::Path(ep) = node.func.as_ref() {
            let segs: Vec<&syn::PathSegment> = ep.path.segments.iter().collect();
            if segs.len() >= 2
                && segs[segs.len() - 1].ident == "with_capacity"
                && WITH_CAPACITY_TYPES.contains(&segs[segs.len() - 2].ident.to_string().as_str())
                && let Some(arg) = node.args.first()
                && !is_bounded_cap_expr(arg, &self.bounded_vars)
            {
                let call_line = segs[segs.len() - 1].ident.span().start().line;
                let type_line = segs[segs.len() - 2].ident.span().start().line;
                if !has_header_marker(self.src, call_line, "// mem-bounded:")
                    && !has_header_marker(self.src, type_line, "// mem-bounded:")
                {
                    self.hits.insert(call_line);
                }
            }
        }
        visit::visit_expr_call(self, node);
    }
}

/// `ADR-0113` / `ADR-0119`: flags non-constant `Vec`/`VecDeque`/`HashMap`/`FxMap::with_capacity`
/// calls in data-path crates unless explicitly clamped (`.min(...)`), linearly sized by an
/// already-resident `.len()`, using `Tracked*`/`Accounting*`, or carrying an explicit
/// `// mem-bounded: <reason>` marker. Fails closed on `syn` parse errors.
pub(crate) fn unbounded_with_capacity(src: &Source) -> Res<BTreeSet<usize>> {
    let file = parse_syn_file(src)?;
    let mut visitor = WithCapacityVisitor {
        src,
        bounded_vars: BTreeSet::new(),
        hits: BTreeSet::new(),
    };
    visitor.visit_file(&file);
    Ok(visitor.hits)
}
