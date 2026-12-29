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
