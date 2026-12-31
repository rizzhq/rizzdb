//! Static memory-accounting enforcement rules (`ADR-0113`).
//!
//! 1. [`memory_method_bans`]: forbids `MemoryManager::unlimited`, `MemoryManager::new`, and
//!    `QueryMemoryPool::new` in production code, and requires an explicit
//!    `// mem-mandatory: <reason>` marker on `reserve_mandatory`, `grow_mandatory`, and
//!    `resize_mandatory` calls.
//! 2. [`byte_estimator_wildcards`]: forbids `_ =>` wildcard match arms inside integer-returning
//!    `*_bytes` / `approx_bytes` functions so adding a new enum variant cannot silently default to
//!    `0 B`.
//! 3. [`unbounded_dynamic_allocations`]: flags unclamped dynamic allocations (`with_capacity`,
//!    repeat-form `vec![x; n]`, `.resize`/`.resize_with`, `.reserve`/`.reserve_exact`) across
//!    data-path and untrusted-input crates unless bounded by a constant, `.min`/`.clamp`, an
//!    already-resident `.len()`, or an explicit `// alloc-bounded: <reason>` marker.

use std::collections::{BTreeMap, BTreeSet};

use proc_macro2::Span;
use syn::parse::{Parse, ParseStream};
use syn::visit::{self, Visit};

use crate::tokens::{Kind, Tok, direct, path_sep, test_only};

use super::safety_rules::testing_only;
use super::{Res, Source, marked, walk};

const MANDATORY_METHODS: [&str; 3] = ["reserve_mandatory", "grow_mandatory", "resize_mandatory"];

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

const ALLOC_BOUNDED_MARKER: &str = "// alloc-bounded:";

const WITH_CAPACITY_TYPES: [&str; 7] = [
    "Vec", "VecDeque", "HashMap", "HashSet", "FxMap", "FxSet", "String",
];

const BUDGET_RESERVE_RECEIVERS: [&str; 8] = [
    "pool",
    "budget",
    "statement",
    "stmt",
    "manager",
    "memory",
    "reservation",
    "gathered",
];

/// Parses the repeat form of `vec![elem; len]` (rejecting list literals `vec![a, b]`).
struct VecRepeat {
    elem: syn::Expr,
    len: syn::Expr,
}

impl Parse for VecRepeat {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let elem: syn::Expr = input.parse()?;
        let _semi: syn::Token![;] = input.parse()?;
        let len: syn::Expr = input.parse()?;
        if !input.is_empty() {
            return Err(input.error("unexpected trailing tokens in vec![elem; len]"));
        }
        Ok(Self { elem, len })
    }
}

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
        syn::Expr::MethodCall(m) if m.method == "saturating_mul" && m.args.len() == 1 => {
            (is_resident_len_expr(&m.receiver, bounded_vars) && small_int_lit(&m.args[0]))
                || (small_int_lit(&m.receiver) && is_resident_len_expr(&m.args[0], bounded_vars))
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

/// Returns `true` when `expr` is clearly a budget/pool/manager handle whose `.reserve(bytes)`
/// accounts memory (`Result`) rather than pre-allocating a `Vec`/`String`/`HashMap`.
fn is_budget_reserve_receiver(expr: &syn::Expr) -> bool {
    match expr {
        syn::Expr::Path(p) => p
            .path
            .get_ident()
            .is_some_and(|id| BUDGET_RESERVE_RECEIVERS.contains(&id.to_string().as_str())),
        syn::Expr::Field(f) => match &f.member {
            syn::Member::Named(id) => BUDGET_RESERVE_RECEIVERS.contains(&id.to_string().as_str()),
            syn::Member::Unnamed(_) => false,
        },
        syn::Expr::MethodCall(m) => {
            m.method == "get" || BUDGET_RESERVE_RECEIVERS.contains(&m.method.to_string().as_str())
        }
        syn::Expr::Paren(p) => is_budget_reserve_receiver(&p.expr),
        syn::Expr::Group(g) => is_budget_reserve_receiver(&g.expr),
        syn::Expr::Reference(r) => is_budget_reserve_receiver(&r.expr),
        _ => false,
    }
}

fn is_reserve_method_call(expr: &syn::Expr) -> bool {
    matches!(
        expr,
        syn::Expr::MethodCall(m) if m.method == "reserve" && m.args.len() == 1
    )
}

struct DynamicAllocVisitor<'a> {
    src: &'a Source,
    bounded_vars: BTreeSet<String>,
    /// Line numbers of `.reserve(...)` calls whose return value is consumed (so they are
    /// `Result`-returning budget reservations, not unit-returning `Vec::reserve` calls).
    value_reserve_lines: BTreeSet<usize>,
    hits: BTreeSet<usize>,
}

impl DynamicAllocVisitor<'_> {
    fn mark_if_value_reserve(&mut self, expr: &syn::Expr) {
        if let syn::Expr::MethodCall(m) = expr
            && m.method == "reserve"
            && m.args.len() == 1
        {
            self.value_reserve_lines
                .insert(m.method.span().start().line);
        }
    }

    fn record_if_unmarked(&mut self, line: usize, anchor_line: usize) {
        if !has_header_marker(self.src, line, ALLOC_BOUNDED_MARKER)
            && !has_header_marker(self.src, anchor_line, ALLOC_BOUNDED_MARKER)
        {
            self.hits.insert(line);
        }
    }
}

impl<'ast> Visit<'ast> for DynamicAllocVisitor<'_> {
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

    fn visit_expr_closure(&mut self, node: &'ast syn::ExprClosure) {
        let saved = self.bounded_vars.clone();
        visit::visit_expr_closure(self, node);
        self.bounded_vars = saved;
    }

    fn visit_local(&mut self, node: &'ast syn::Local) {
        if let Some(init) = &node.init {
            self.mark_if_value_reserve(&init.expr);
        }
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

    fn visit_expr_try(&mut self, node: &'ast syn::ExprTry) {
        self.mark_if_value_reserve(&node.expr);
        visit::visit_expr_try(self, node);
    }

    fn visit_expr_match(&mut self, node: &'ast syn::ExprMatch) {
        self.mark_if_value_reserve(&node.expr);
        visit::visit_expr_match(self, node);
    }

    fn visit_expr_let(&mut self, node: &'ast syn::ExprLet) {
        self.mark_if_value_reserve(&node.expr);
        visit::visit_expr_let(self, node);
    }

    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        for arg in &node.args {
            self.mark_if_value_reserve(arg);
        }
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
                self.record_if_unmarked(call_line, type_line);
            }
        }
        visit::visit_expr_call(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        for arg in &node.args {
            self.mark_if_value_reserve(arg);
        }
        if is_reserve_method_call(&node.receiver) {
            self.mark_if_value_reserve(&node.receiver);
        }
        let method = node.method.to_string();
        let call_line = node.method.span().start().line;
        let is_collection_alloc = match method.as_str() {
            "resize" | "resize_with" => node.args.len() == 2,
            "reserve_exact" => node.args.len() == 1,
            "reserve" => {
                node.args.len() == 1
                    && !self.value_reserve_lines.contains(&call_line)
                    && !is_budget_reserve_receiver(&node.receiver)
            }
            _ => false,
        };
        if is_collection_alloc
            && let Some(arg) = node.args.first()
            && !is_bounded_cap_expr(arg, &self.bounded_vars)
        {
            self.record_if_unmarked(call_line, call_line);
        }
        visit::visit_expr_method_call(self, node);
    }

    fn visit_expr_macro(&mut self, node: &'ast syn::ExprMacro) {
        let is_vec_mac = node
            .mac
            .path
            .segments
            .last()
            .is_some_and(|seg| seg.ident == "vec");
        if is_vec_mac && let Ok(rep) = syn::parse2::<VecRepeat>(node.mac.tokens.clone()) {
            if !is_bounded_cap_expr(&rep.len, &self.bounded_vars) {
                let mac_line = node
                    .mac
                    .path
                    .segments
                    .last()
                    .map_or(1, |seg| seg.ident.span().start().line);
                self.record_if_unmarked(mac_line, mac_line);
            }
            self.visit_expr(&rep.elem);
            self.visit_expr(&rep.len);
        }
        visit::visit_expr_macro(self, node);
    }
}

/// `ADR-0113` / `ADR-0119`: flags unclamped dynamic allocations (`with_capacity`, repeat-form
/// `vec![expr; n]`, `.resize`/`.resize_with`, `.reserve`/`.reserve_exact`) in data-path and
/// untrusted-input crates unless explicitly clamped (`.min`/`.clamp`), constant, linearly sized by
/// an already-resident `.len()`, using `Tracked*`/`Accounting*`, or carrying an explicit
/// `// alloc-bounded: <reason>` marker. Fails closed on `syn` parse errors.
pub(crate) fn unbounded_dynamic_allocations(src: &Source) -> Res<BTreeSet<usize>> {
    let file = parse_syn_file(src)?;
    let mut visitor = DynamicAllocVisitor {
        src,
        bounded_vars: BTreeSet::new(),
        value_reserve_lines: BTreeSet::new(),
        hits: BTreeSet::new(),
    };
    visitor.visit_file(&file);
    Ok(visitor.hits)
}

struct UnmeteredDecodeVisitor<'a> {
    src: &'a Source,
    hits: BTreeSet<usize>,
}

impl UnmeteredDecodeVisitor<'_> {
    fn is_annotated(&self, line: usize) -> bool {
        has_header_marker(self.src, line, ALLOC_BOUNDED_MARKER)
    }

    fn record(&mut self, line: usize) {
        if !self.is_annotated(line) {
            self.hits.insert(line);
        }
    }

    fn is_array_def_file(&self) -> bool {
        self.src.rel.ends_with("crates/rizzdb-core/src/array.rs")
    }

    fn scan_macro_tokens(&mut self, tokens: proc_macro2::TokenStream) {
        use proc_macro2::TokenTree;
        let flat: Vec<TokenTree> = tokens.into_iter().collect();
        let mut i = 0;
        while i < flat.len() {
            match &flat[i] {
                TokenTree::Group(g) => {
                    self.scan_macro_tokens(g.stream());
                }
                TokenTree::Ident(id) if id == "decode_values" => {
                    self.record(id.span().start().line);
                }
                TokenTree::Ident(id) if id == "parse_pg_array" && !self.is_array_def_file() => {
                    self.record(id.span().start().line);
                }
                TokenTree::Ident(ty) if ty == "JsonTape" => {
                    if let (
                        Some(TokenTree::Punct(p1)),
                        Some(TokenTree::Punct(p2)),
                        Some(TokenTree::Ident(f)),
                    ) = (flat.get(i + 1), flat.get(i + 2), flat.get(i + 3))
                        && p1.as_char() == ':'
                        && p2.as_char() == ':'
                        && f == "parse"
                    {
                        self.record(f.span().start().line);
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }
}

fn type_ends_with(ty: &syn::Type, name: &str) -> bool {
    matches!(
        ty,
        syn::Type::Path(tp) if tp.path.segments.last().is_some_and(|s| s.ident == name)
    )
}

impl<'ast> Visit<'ast> for UnmeteredDecodeVisitor<'_> {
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

    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_item_impl(self, node);
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_impl_item_fn(self, node);
    }

    fn visit_item_use(&mut self, node: &'ast syn::ItemUse) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_item_use(self, node);
    }

    fn visit_item_macro(&mut self, node: &'ast syn::ItemMacro) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_item_macro(self, node);
    }

    fn visit_stmt_macro(&mut self, node: &'ast syn::StmtMacro) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_stmt_macro(self, node);
    }

    fn visit_impl_item_macro(&mut self, node: &'ast syn::ImplItemMacro) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_impl_item_macro(self, node);
    }

    fn visit_expr_macro(&mut self, node: &'ast syn::ExprMacro) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_expr_macro(self, node);
    }

    fn visit_use_rename(&mut self, node: &'ast syn::UseRename) {
        let is_banned = node.ident == "decode_values"
            || node.ident == "JsonTape"
            || (node.ident == "parse_pg_array" && !self.is_array_def_file());
        if is_banned {
            self.record(node.ident.span().start().line);
        }
        visit::visit_use_rename(self, node);
    }

    fn visit_expr_path(&mut self, ep: &'ast syn::ExprPath) {
        let mut segs = ep.path.segments.iter().rev();
        if let Some(func) = segs.next() {
            let prev = segs.next();
            let is_json_tape_parse = func.ident == "parse"
                && (prev.is_some_and(|s| s.ident == "JsonTape")
                    || ep
                        .qself
                        .as_ref()
                        .is_some_and(|qs| type_ends_with(&qs.ty, "JsonTape")));
            let is_ufcs_decode_values = func.ident == "decode_values"
                && (prev.is_some_and(|s| s.ident == "ArrayVal")
                    || ep
                        .qself
                        .as_ref()
                        .is_some_and(|qs| type_ends_with(&qs.ty, "ArrayVal")));
            let is_parse_pg_array = func.ident == "parse_pg_array" && !self.is_array_def_file();
            if is_json_tape_parse || is_ufcs_decode_values || is_parse_pg_array {
                self.record(func.ident.span().start().line);
            }
        }
        visit::visit_expr_path(self, ep);
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        if node.method == "decode_values" {
            self.record(node.method.span().start().line);
        }
        visit::visit_expr_method_call(self, node);
    }

    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        self.scan_macro_tokens(node.tokens.clone());
        visit::visit_macro(self, node);
    }
}

/// `ADR-0105` / `ADR-0113`: forbids unmetered `JsonTape::parse(...)`, `.decode_values()`, and
/// `parse_pg_array(...)` calls/references in production code (including `<T>::` qself, UFCS,
/// parenthesized callees, function-item values, `use ... as` renames, and expression/statement/item
/// macro inputs) unless explicitly bounded and annotated with `// alloc-bounded: <reason>`. Fails
/// closed on `syn` parse errors.
pub(crate) fn unmetered_decode_calls(src: &Source) -> Res<BTreeSet<usize>> {
    let file = parse_syn_file(src)?;
    let mut visitor = UnmeteredDecodeVisitor {
        src,
        hits: BTreeSet::new(),
    };
    visitor.visit_file(&file);
    Ok(visitor.hits)
}
