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
use super::{Source, marked, walk};

const MANDATORY_METHODS: [&str; 3] = ["reserve_mandatory", "grow_mandatory", "resize_mandatory"];

const RAW_COLLECTION_TYPES: [&str; 6] = [
    "Vec", "HashMap", "BTreeMap", "VecDeque", "HashSet", "BTreeSet",
];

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
            // `MemoryManager::unlimited` or `QueryMemoryPool::new` (associated path).
            if i + 3 < t.len() && path_sep(t, i + 1) {
                if t[i].is_ident("MemoryManager") && t[i + 3].is_ident("unlimited") {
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
fn is_test_or_testing_attr(attrs: &[syn::Attribute]) -> bool {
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

/// `ADR-0113`: forbids `_ =>` wildcard match arms inside integer-returning `*_bytes` /
/// `approx_bytes` functions in `rizzdb-core` and `rizzdb-index` so new enum variants cannot
/// silently default to `0 B`.
pub(crate) fn byte_estimator_wildcards(src: &Source) -> BTreeSet<usize> {
    let text = src.lines.join("\n");
    let Ok(file) = syn::parse_file(&text) else {
        return BTreeSet::new();
    };
    let mut visitor = WildcardVisitor {
        in_estimator: false,
        hits: BTreeSet::new(),
    };
    visitor.visit_file(&file);
    visitor.hits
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
        syn::Type::Reference(r) => raw_collection_span(&r.elem),
        syn::Type::Slice(s) => raw_collection_span(&s.elem),
        syn::Type::Tuple(t) => t.elems.iter().find_map(raw_collection_span),
        _ => None,
    }
}

struct StructCollectionVisitor<'a> {
    src: &'a Source,
    hits: BTreeSet<usize>,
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
        for field in &node.fields {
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

/// `ADR-0113`: requires production `struct` fields of raw `std` collection types (`Vec`,
/// `HashMap`, `BTreeMap`, `VecDeque`, `HashSet`, `BTreeSet`) in data-path crates to use
/// `Tracked*`/`Accounting*` wrappers or carry an explicit `// mem-bounded: <reason>` marker
/// (on the field or on the struct declaration).
pub(crate) fn untracked_struct_collections(src: &Source) -> BTreeSet<usize> {
    let text = src.lines.join("\n");
    let Ok(file) = syn::parse_file(&text) else {
        return BTreeSet::new();
    };
    let mut visitor = StructCollectionVisitor {
        src,
        hits: BTreeSet::new(),
    };
    visitor.visit_file(&file);
    visitor.hits
}
