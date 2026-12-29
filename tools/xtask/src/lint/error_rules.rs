//! Low-level typed error boundary lint rule (`ADR-0124`).
//!
//! Forbids `Result<..., String>` (including `std::result::Result` and `core::result::Result`)
//! in production code of low-level storage and wire crates (`rizzdb-lsm`, `rizzdb-log`,
//! `rizzdb-wire`, `rizzdb-server/src/wire`) so corrupt-input decode paths stay zero-allocation
//! (`Copy` error enums) and free of `core::fmt::num` Kani/CBMC blowups.

use std::collections::BTreeSet;

use syn::visit::{self, Visit};

use super::memory_rules::{is_test_or_testing_attr, parse_syn_file};
use super::{Res, Source};

fn result_segment(path: &syn::Path) -> Option<&syn::PathSegment> {
    let segs: Vec<&syn::PathSegment> = path.segments.iter().collect();
    match segs.as_slice() {
        [only] if only.ident == "Result" => Some(*only),
        [res, _assoc] if res.ident == "Result" => Some(*res),
        [root, mid, leaf]
            if (root.ident == "std" || root.ident == "core")
                && root.arguments.is_none()
                && mid.ident == "result"
                && mid.arguments.is_none()
                && leaf.ident == "Result" =>
        {
            Some(*leaf)
        }
        [root, mid, res, _assoc]
            if (root.ident == "std" || root.ident == "core")
                && root.arguments.is_none()
                && mid.ident == "result"
                && mid.arguments.is_none()
                && res.ident == "Result" =>
        {
            Some(*res)
        }
        _ => None,
    }
}

fn is_string_path(path: &syn::Path) -> bool {
    let segs: Vec<&syn::PathSegment> = path.segments.iter().collect();
    match segs.as_slice() {
        [only] => only.ident == "String" && only.arguments.is_none(),
        [root, mid, leaf] => {
            (root.ident == "std" || root.ident == "alloc")
                && root.arguments.is_none()
                && mid.ident == "string"
                && mid.arguments.is_none()
                && leaf.ident == "String"
                && leaf.arguments.is_none()
        }
        _ => false,
    }
}

fn is_string_type(ty: &syn::Type) -> bool {
    match ty {
        syn::Type::Path(tp) => tp.qself.is_none() && is_string_path(&tp.path),
        syn::Type::Group(g) => is_string_type(&g.elem),
        syn::Type::Paren(p) => is_string_type(&p.elem),
        _ => false,
    }
}

fn has_string_err_arg(args: &syn::PathArguments) -> bool {
    let syn::PathArguments::AngleBracketed(ab) = args else {
        return false;
    };
    let mut type_args = ab.args.iter().filter_map(|arg| match arg {
        syn::GenericArgument::Type(ty) => Some(ty),
        _ => None,
    });
    let _ok_ty = type_args.next();
    let Some(err_ty) = type_args.next() else {
        return false;
    };
    type_args.next().is_none() && is_string_type(err_ty)
}

struct ResultStringVisitor {
    hits: BTreeSet<usize>,
}

impl<'ast> Visit<'ast> for ResultStringVisitor {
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

    fn visit_item_struct(&mut self, node: &'ast syn::ItemStruct) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_item_struct(self, node);
    }

    fn visit_item_enum(&mut self, node: &'ast syn::ItemEnum) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_item_enum(self, node);
    }

    fn visit_item_trait(&mut self, node: &'ast syn::ItemTrait) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_item_trait(self, node);
    }

    fn visit_item_type(&mut self, node: &'ast syn::ItemType) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_item_type(self, node);
    }

    fn visit_item_const(&mut self, node: &'ast syn::ItemConst) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_item_const(self, node);
    }

    fn visit_item_static(&mut self, node: &'ast syn::ItemStatic) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_item_static(self, node);
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_impl_item_fn(self, node);
    }

    fn visit_impl_item_type(&mut self, node: &'ast syn::ImplItemType) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_impl_item_type(self, node);
    }

    fn visit_impl_item_const(&mut self, node: &'ast syn::ImplItemConst) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_impl_item_const(self, node);
    }

    fn visit_trait_item_fn(&mut self, node: &'ast syn::TraitItemFn) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_trait_item_fn(self, node);
    }

    fn visit_trait_item_type(&mut self, node: &'ast syn::TraitItemType) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_trait_item_type(self, node);
    }

    fn visit_trait_item_const(&mut self, node: &'ast syn::TraitItemConst) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_trait_item_const(self, node);
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        if let Some(res_seg) = result_segment(path)
            && has_string_err_arg(&res_seg.arguments)
        {
            self.hits.insert(res_seg.ident.span().start().line);
        }
        visit::visit_path(self, path);
    }
}

/// `ADR-0124`: flags any production `Result<..., String>` (or `std::result::Result` /
/// `core::result::Result`) outside `#[cfg(test)]`, `#[cfg(kani)]`, and
/// `#[cfg(feature = "testing")]`.
pub(crate) fn result_string_errors(src: &Source) -> Res<BTreeSet<usize>> {
    let file = parse_syn_file(src)?;
    let mut visitor = ResultStringVisitor {
        hits: BTreeSet::new(),
    };
    visitor.visit_file(&file);
    Ok(visitor.hits)
}

const STRING_MATCH_METHODS: &[&str] = &[
    "contains",
    "starts_with",
    "ends_with",
    "strip_prefix",
    "strip_suffix",
    "split_once",
    "find",
    "eq_ignore_ascii_case",
];

const ERROR_VAR_NAMES: &[&str] = &["err", "e", "error", "cause", "io_err"];

fn is_error_variant_path(path: &syn::Path) -> bool {
    let segs: Vec<&syn::PathSegment> = path.segments.iter().collect();
    segs.len() >= 2 && segs[segs.len() - 2].ident == "Error"
}

fn collect_error_prose_bindings(pat: &syn::Pat, out: &mut BTreeSet<String>) {
    match pat {
        syn::Pat::Struct(ps) => {
            if is_error_variant_path(&ps.path) {
                for field in &ps.fields {
                    let fname = match &field.member {
                        syn::Member::Named(id) => id.to_string(),
                        syn::Member::Unnamed(_) => continue,
                    };
                    if fname == "message" || fname == "reason" {
                        collect_pat_idents(&field.pat, out);
                    }
                }
            } else {
                for field in &ps.fields {
                    collect_error_prose_bindings(&field.pat, out);
                }
            }
        }
        syn::Pat::TupleStruct(pt) => {
            for elem in &pt.elems {
                collect_error_prose_bindings(elem, out);
            }
        }
        syn::Pat::Tuple(pt) => {
            for elem in &pt.elems {
                collect_error_prose_bindings(elem, out);
            }
        }
        syn::Pat::Reference(pr) => collect_error_prose_bindings(&pr.pat, out),
        syn::Pat::Or(po) => {
            for case in &po.cases {
                collect_error_prose_bindings(case, out);
            }
        }
        syn::Pat::Slice(ps) => {
            for elem in &ps.elems {
                collect_error_prose_bindings(elem, out);
            }
        }
        syn::Pat::Paren(pp) => collect_error_prose_bindings(&pp.pat, out),
        syn::Pat::Type(pt) => collect_error_prose_bindings(&pt.pat, out),
        syn::Pat::Ident(pi) => {
            if let Some((_, sub)) = &pi.subpat {
                collect_error_prose_bindings(sub, out);
            }
        }
        _ => {}
    }
}

fn collect_pat_idents(pat: &syn::Pat, out: &mut BTreeSet<String>) {
    match pat {
        syn::Pat::Ident(pi) => {
            out.insert(pi.ident.to_string());
            if let Some((_, sub)) = &pi.subpat {
                collect_pat_idents(sub, out);
            }
        }
        syn::Pat::Reference(pr) => collect_pat_idents(&pr.pat, out),
        syn::Pat::Paren(pp) => collect_pat_idents(&pp.pat, out),
        syn::Pat::Type(pt) => collect_pat_idents(&pt.pat, out),
        _ => {}
    }
}

fn expr_ident(expr: &syn::Expr) -> Option<String> {
    match expr {
        syn::Expr::Path(ep) => ep.path.get_ident().map(ToString::to_string),
        syn::Expr::Unary(syn::ExprUnary {
            op: syn::UnOp::Deref(_),
            expr,
            ..
        })
        | syn::Expr::Reference(syn::ExprReference { expr, .. })
        | syn::Expr::Paren(syn::ExprParen { expr, .. })
        | syn::Expr::Group(syn::ExprGroup { expr, .. }) => expr_ident(expr),
        _ => None,
    }
}

fn is_error_to_string_call(expr: &syn::Expr) -> bool {
    let syn::Expr::MethodCall(mc) = expr else {
        return false;
    };
    if mc.method != "to_string" || !mc.args.is_empty() {
        return false;
    }
    expr_ident(&mc.receiver).is_some_and(|id| ERROR_VAR_NAMES.contains(&id.as_str()))
}

fn collect_let_chain_bindings(expr: &syn::Expr, out: &mut BTreeSet<String>) {
    match expr {
        syn::Expr::Let(el) => collect_error_prose_bindings(&el.pat, out),
        syn::Expr::Binary(eb) if matches!(eb.op, syn::BinOp::And(_)) => {
            collect_let_chain_bindings(&eb.left, out);
            collect_let_chain_bindings(&eb.right, out);
        }
        syn::Expr::Paren(ep) => collect_let_chain_bindings(&ep.expr, out),
        _ => {}
    }
}

struct ErrorStringMatchVisitor {
    scopes: Vec<BTreeSet<String>>,
    hits: BTreeSet<usize>,
}

impl ErrorStringMatchVisitor {
    fn is_tracked(&self, name: &str) -> bool {
        self.scopes.iter().rev().any(|s| s.contains(name))
    }

    fn push_scope(&mut self, bindings: BTreeSet<String>) {
        self.scopes.push(bindings);
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    fn is_tracked_expr(&self, expr: &syn::Expr) -> bool {
        expr_ident(expr).is_some_and(|id| self.is_tracked(&id)) || is_error_to_string_call(expr)
    }
}

impl<'ast> Visit<'ast> for ErrorStringMatchVisitor {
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

    fn visit_trait_item_fn(&mut self, node: &'ast syn::TraitItemFn) {
        if is_test_or_testing_attr(&node.attrs) {
            return;
        }
        visit::visit_trait_item_fn(self, node);
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        let mut bound = BTreeSet::new();
        collect_error_prose_bindings(&arm.pat, &mut bound);
        self.push_scope(bound);
        visit::visit_arm(self, arm);
        self.pop_scope();
    }

    fn visit_expr_if(&mut self, node: &'ast syn::ExprIf) {
        let mut bound = BTreeSet::new();
        collect_let_chain_bindings(&node.cond, &mut bound);
        self.push_scope(bound);
        self.visit_expr(&node.cond);
        self.visit_block(&node.then_branch);
        self.pop_scope();
        if let Some((_, else_branch)) = &node.else_branch {
            self.visit_expr(else_branch);
        }
    }

    fn visit_expr_while(&mut self, node: &'ast syn::ExprWhile) {
        let mut bound = BTreeSet::new();
        collect_let_chain_bindings(&node.cond, &mut bound);
        self.push_scope(bound);
        self.visit_expr(&node.cond);
        self.visit_block(&node.body);
        self.pop_scope();
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        self.push_scope(BTreeSet::new());
        for stmt in &block.stmts {
            if let syn::Stmt::Local(local) = stmt {
                let mut bound = BTreeSet::new();
                collect_error_prose_bindings(&local.pat, &mut bound);
                if let Some(init) = &local.init {
                    if is_error_to_string_call(&init.expr) {
                        collect_pat_idents(&local.pat, &mut bound);
                    }
                    self.visit_expr(&init.expr);
                    if let Some((_, diverge)) = &init.diverge {
                        self.visit_expr(diverge);
                    }
                }
                if let Some(top) = self.scopes.last_mut() {
                    top.extend(bound);
                }
            } else {
                self.visit_stmt(stmt);
            }
        }
        self.pop_scope();
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        let method = node.method.to_string();
        if STRING_MATCH_METHODS.contains(&method.as_str()) && self.is_tracked_expr(&node.receiver) {
            self.hits.insert(node.method.span().start().line);
        }
        visit::visit_expr_method_call(self, node);
    }

    fn visit_expr_binary(&mut self, node: &'ast syn::ExprBinary) {
        if matches!(node.op, syn::BinOp::Eq(_) | syn::BinOp::Ne(_)) {
            let lhs_tracked = self.is_tracked_expr(&node.left);
            let rhs_tracked = self.is_tracked_expr(&node.right);
            if lhs_tracked || rhs_tracked {
                let other = if lhs_tracked { &node.right } else { &node.left };
                let is_string_lit = matches!(
                    other.as_ref(),
                    syn::Expr::Lit(syn::ExprLit {
                        lit: syn::Lit::Str(_),
                        ..
                    })
                );
                let is_message_call = matches!(
                    other.as_ref(),
                    syn::Expr::MethodCall(mc) if mc.method == "message"
                );
                if is_string_lit || is_message_call {
                    self.hits.insert(match &node.op {
                        syn::BinOp::Eq(t) => t.spans[0].start().line,
                        syn::BinOp::Ne(t) => t.spans[0].start().line,
                        _ => unreachable!(),
                    });
                }
            }
        }
        visit::visit_expr_binary(self, node);
    }
}

/// `ADR-0125`: flags production code that branches on `Error` prose (`message` / `reason` fields
/// destructured from `Error::*` or `<err>.to_string()`) via string matching (`.contains`,
/// `.starts_with`, `.ends_with`, `.strip_prefix`, `.strip_suffix`, `.split_once`, `.find`,
/// `.eq_ignore_ascii_case`, or equality against string literals).
pub(crate) fn error_string_matching(src: &Source) -> Res<BTreeSet<usize>> {
    let file = parse_syn_file(src)?;
    let mut visitor = ErrorStringMatchVisitor {
        scopes: Vec::new(),
        hits: BTreeSet::new(),
    };
    visitor.visit_file(&file);
    Ok(visitor.hits)
}
