//! Full Rust AST (`syn`) analysis for `cargo xtask health`: test-cfg filtering,
//! cognitive complexity, function LOC, panic/unsafe hygiene, and normalized tokens.

use super::RUST_KEYWORDS;
use crate::tokens::{Kind, Tok, lex};
use syn::visit::{self, Visit};

#[derive(Debug, Clone)]
pub(super) struct FnMetrics {
    pub(super) name: String,
    pub(super) start_line: usize,
    pub(super) loc: usize,
    pub(super) cog_complexity: usize,
    pub(super) max_ctrl_depth: usize,
}

#[derive(Debug)]
pub(super) struct FileMetrics {
    pub(super) rel: String,
    pub(super) subsystem: &'static str,
    pub(super) prod_loc: usize,
    pub(super) fns: Vec<FnMetrics>,
    pub(super) max_ctrl_depth: usize,
    pub(super) panics: usize,
    pub(super) unsafe_cnt: usize,
    pub(super) disallowed_allows: usize,
    pub(super) direct_vfs_handles: usize,
    pub(super) mem_bounded: usize,
    pub(super) norm_tokens: Vec<String>,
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
    pub(super) max_ctrl_depth: usize,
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
    pub(super) fns: Vec<FnMetrics>,
    pub(super) panics: usize,
    pub(super) unsafe_cnt: usize,
    pub(super) disallowed_allows: usize,
    pub(super) direct_vfs_handles: usize,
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

pub(super) fn analyze_source(
    rel: &str,
    subsystem: &'static str,
    text: &str,
) -> Result<FileMetrics, String> {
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
