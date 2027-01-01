//! Static trait-conformance registry, wrapper-forwarding completeness, and
//! `#[allow(clippy::disallowed_*)]` allowlist enforcement (`ADR-0119`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use syn::visit::{self, Visit};

use super::memory_rules::{is_test_or_testing_attr, parse_syn_file};
use super::{Res, Source};

/// Returns `true` only for `#[cfg(test)]` (unit-test-only modules/items), keeping
/// `#[cfg(feature = "testing")]`, `#[cfg(shuttle)]`, and `#[cfg(loom)]` shared test-infra impls
/// visible to trait discovery.
fn is_unit_test_attr(attrs: &[syn::Attribute]) -> bool {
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
            || (!compact.contains("not(test)")
                && (compact.contains("(test,")
                    || compact.contains(",test)")
                    || compact.contains(",test,")))
        {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// 1. Governed `#[allow|expect(clippy::disallowed_methods | disallowed_types)]`
//    and forbidden production lint suppressions (`ADR-0119`, `ADR-0126`).
// ---------------------------------------------------------------------------

const DISALLOWED_OS_LINTS: &[&str] = &["disallowed_methods", "disallowed_types"];

const FORBIDDEN_PROD_LINTS: &[&str] = &[
    "result_large_err",
    "unwrap_used",
    "todo",
    "unimplemented",
    "dbg_macro",
    "undocumented_unsafe_blocks",
];

fn is_test_cfg_compact(compact: &str) -> bool {
    compact == "test"
        || compact == "kani"
        || compact == "loom"
        || compact == "shuttle"
        || compact == "feature=\"testing\""
        || (compact.contains("test") && !compact.contains("not(test)"))
        || (compact.contains("feature=\"testing\"")
            && !compact.contains("not(feature=\"testing\")"))
        || (compact.contains("loom") && !compact.contains("not(loom)"))
        || (compact.contains("shuttle") && !compact.contains("not(shuttle)"))
        || (compact.contains("kani") && !compact.contains("not(kani)"))
}

fn is_test_or_concurrency_test_attr(attrs: &[syn::Attribute]) -> bool {
    if is_test_or_testing_attr(attrs) {
        return true;
    }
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
        if is_test_cfg_compact(&compact) {
            return true;
        }
    }
    false
}

fn lint_list_mentions(list: &syn::MetaList, targets: &[&str]) -> bool {
    let mut matched = false;
    let parsed = list.parse_nested_meta(|meta| {
        if meta.path.is_ident("reason") {
            let _ = meta.value()?.parse::<syn::LitStr>()?;
            return Ok(());
        }
        if let Some(seg) = meta.path.segments.last() {
            let name = seg.ident.to_string();
            if targets.contains(&name.as_str()) {
                matched = true;
            }
        }
        if meta.input.peek(syn::token::Paren) {
            let _content;
            syn::parenthesized!(_content in meta.input);
        } else if meta.input.peek(syn::Token![=]) {
            let _ = meta.value()?.parse::<syn::Expr>()?;
        }
        Ok(())
    });
    if parsed.is_ok() {
        return matched;
    }
    // Fail-closed fallback on unusual token shapes inside allow/expect lists.
    let tokens = list.tokens.to_string();
    targets.iter().any(|t| tokens.contains(t))
}

fn meta_suppresses_any(meta: &syn::Meta, targets: &[&str]) -> bool {
    let syn::Meta::List(list) = meta else {
        return false;
    };
    if list.path.is_ident("allow") || list.path.is_ident("expect") {
        return lint_list_mentions(list, targets);
    }
    if list.path.is_ident("cfg_attr") {
        let Ok(nested) = list.parse_args_with(
            syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
        ) else {
            let tokens = list.tokens.to_string();
            return targets.iter().any(|t| tokens.contains(t));
        };
        let mut iter = nested.iter();
        let Some(pred) = iter.next() else {
            return false;
        };
        let pred_tokens = quote_meta_compact(pred);
        if is_test_cfg_compact(&pred_tokens) {
            return false;
        }
        return iter.any(|item| meta_suppresses_any(item, targets));
    }
    false
}

fn quote_meta_compact(meta: &syn::Meta) -> String {
    let raw = match meta {
        syn::Meta::Path(p) => p
            .segments
            .iter()
            .map(|s| s.ident.to_string())
            .collect::<Vec<_>>()
            .join("::"),
        syn::Meta::List(l) => format!(
            "{}({})",
            l.path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect::<Vec<_>>()
                .join("::"),
            l.tokens
        ),
        syn::Meta::NameValue(nv) => {
            let path = nv
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect::<Vec<_>>()
                .join("::");
            let val = match &nv.value {
                syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(s),
                    ..
                }) => format!("\"{}\"", s.value()),
                _ => String::new(),
            };
            format!("{path}={val}")
        }
    };
    raw.chars().filter(|c| !c.is_whitespace()).collect()
}

fn attr_suppresses_any(attr: &syn::Attribute, targets: &[&str]) -> Option<usize> {
    if meta_suppresses_any(&attr.meta, targets) {
        Some(attr.pound_token.span.start().line)
    } else {
        None
    }
}

struct LintSuppressionVisitor<'a> {
    targets: &'a [&'a str],
    hits: BTreeSet<usize>,
}

impl LintSuppressionVisitor<'_> {
    fn check_attrs(&mut self, attrs: &[syn::Attribute]) {
        for attr in attrs {
            if let Some(line) = attr_suppresses_any(attr, self.targets) {
                self.hits.insert(line);
            }
        }
    }
}

impl<'ast> Visit<'ast> for LintSuppressionVisitor<'_> {
    fn visit_file(&mut self, node: &'ast syn::File) {
        self.check_attrs(&node.attrs);
        visit::visit_file(self, node);
    }

    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if is_test_or_concurrency_test_attr(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        visit::visit_item_mod(self, node);
    }

    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        if is_test_or_concurrency_test_attr(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        visit::visit_item_impl(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if is_test_or_concurrency_test_attr(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        visit::visit_item_fn(self, node);
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        if is_test_or_concurrency_test_attr(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        visit::visit_impl_item_fn(self, node);
    }

    fn visit_item_struct(&mut self, node: &'ast syn::ItemStruct) {
        if is_test_or_concurrency_test_attr(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        visit::visit_item_struct(self, node);
    }

    fn visit_item_enum(&mut self, node: &'ast syn::ItemEnum) {
        if is_test_or_concurrency_test_attr(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        visit::visit_item_enum(self, node);
    }

    fn visit_item_trait(&mut self, node: &'ast syn::ItemTrait) {
        if is_test_or_concurrency_test_attr(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        visit::visit_item_trait(self, node);
    }

    fn visit_attribute(&mut self, node: &'ast syn::Attribute) {
        if let Some(line) = attr_suppresses_any(node, self.targets) {
            self.hits.insert(line);
        }
    }
}

/// `ADR-0119`: flags any production `allow`, `expect`, or non-test `cfg_attr(..., allow|expect)`
/// referencing `disallowed_methods` or `disallowed_types` outside test/testing/loom/shuttle/kani
/// items. Fails closed on `syn` parse errors.
pub(crate) fn disallowed_allow_attrs(src: &Source) -> Res<BTreeSet<usize>> {
    let file = parse_syn_file(src)?;
    let mut visitor = LintSuppressionVisitor {
        targets: DISALLOWED_OS_LINTS,
        hits: BTreeSet::new(),
    };
    visitor.visit_file(&file);
    Ok(visitor.hits)
}

/// `ADR-0119` / `ADR-0126`: flags any production `allow`, `expect`, or non-test
/// `cfg_attr(..., allow|expect)` suppressing workspace safety/size invariants
/// (`result_large_err`, `unwrap_used`, `todo`, `unimplemented`, `dbg_macro`,
/// `undocumented_unsafe_blocks`). Zero production allowlist. Fails closed on `syn` parse errors.
pub(crate) fn forbidden_prod_lint_attrs(src: &Source) -> Res<BTreeSet<usize>> {
    let file = parse_syn_file(src)?;
    let mut visitor = LintSuppressionVisitor {
        targets: FORBIDDEN_PROD_LINTS,
        hits: BTreeSet::new(),
    };
    visitor.visit_file(&file);
    Ok(visitor.hits)
}

/// Explicit per-file allowlist for production `#[allow(clippy::disallowed_methods | disallowed_types)]`
/// (`ADR-0011`, `ADR-0017`, `ADR-0119`). Every file listed here must actively use the allow;
/// adding a new allow elsewhere in production engine/server crates fails CI.
pub(super) const DISALLOWED_ALLOW_FILES: &[(&str, &str)] = &[
    // Engine OS seams and measurement-only timing hooks.
    (
        "crates/rizzdb-core/src/profile.rs",
        "measurement-only timing",
    ),
    (
        "crates/rizzdb-sync/src/clock.rs",
        "SystemClock OS time seam",
    ),
    (
        "crates/rizzdb-sync/src/locks.rs",
        "lock-wait timing measurement",
    ),
    (
        "crates/rizzdb-log/src/vfs.rs",
        "StdVfs OS filesystem and entropy seam",
    ),
    (
        "crates/rizzdb-log/src/sim/mod.rs",
        "measurement-only timing",
    ),
    (
        "crates/rizzdb-log/src/wal/writer.rs",
        "WAL sync timing measurement",
    ),
    (
        "crates/rizzdb-txn/src/executor/pool.rs",
        "WorkerPool OS thread seam",
    ),
    (
        "crates/rizzdb-txn/src/anatomy.rs",
        "commit latency anatomy measurement",
    ),
    (
        "crates/rizzdb-txn/src/lib.rs",
        "checkpoint/flush timing measurement",
    ),
    (
        "crates/rizzdb-txn/src/txn/commit.rs",
        "commit timing measurement",
    ),
    (
        "crates/rizzdb-query/src/budget.rs",
        "cooperative wall-clock statement timeout",
    ),
    (
        "crates/rizzdb/src/lib.rs",
        "public facade wall-clock statement timeout",
    ),
    // Server OS/network/signal/backup boundary files.
    (
        "crates/rizzdb-server/src/bin/rizzdb-server.rs",
        "CLI secret read and signal escalation thread",
    ),
    (
        "crates/rizzdb-server/src/clock.rs",
        "centralized server wall-clock and sleep gate",
    ),
    (
        "crates/rizzdb-server/src/lib.rs",
        "server listener/shutdown boundary",
    ),
    (
        "crates/rizzdb-server/src/poll_io.rs",
        "OS self-pipe at network boundary",
    ),
    (
        "crates/rizzdb-server/src/pressure.rs",
        "server background memory-pressure watchdog thread boundary",
    ),
    (
        "crates/rizzdb-server/src/protocol/portal_stream.rs",
        "server portal worker thread boundary",
    ),
    (
        "crates/rizzdb-server/src/reactor.rs",
        "OS network reactor worker thread boundary",
    ),
    (
        "crates/rizzdb-server/src/scram.rs",
        "SCRAM auth randomness boundary",
    ),
    (
        "crates/rizzdb-server/src/system.rs",
        "OS cgroup/procfs/statvfs resource detection and Prometheus process telemetry boundary",
    ),
];

// ---------------------------------------------------------------------------
// 2. Trait conformance discovery & wrapper-forwarding completeness
// ---------------------------------------------------------------------------

fn self_type_name(ty: &syn::Type) -> Option<String> {
    match ty {
        syn::Type::Path(tp) => tp.path.segments.last().map(|s| s.ident.to_string()),
        syn::Type::Reference(r) => self_type_name(&r.elem),
        syn::Type::Group(g) => self_type_name(&g.elem),
        syn::Type::Paren(p) => self_type_name(&p.elem),
        _ => None,
    }
}

/// Discovered `impl <Trait> for <Type>` record.
#[derive(Debug, Clone)]
pub(crate) struct DiscoveredImpl {
    pub(crate) trait_name: String,
    pub(crate) type_name: String,
    pub(crate) line: usize,
    pub(crate) methods: BTreeSet<String>,
}

struct TraitImplVisitor {
    impls: Vec<DiscoveredImpl>,
}

impl<'ast> Visit<'ast> for TraitImplVisitor {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if is_unit_test_attr(&node.attrs) {
            return;
        }
        visit::visit_item_mod(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if is_unit_test_attr(&node.attrs) {
            return;
        }
        visit::visit_item_fn(self, node);
    }

    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        if is_unit_test_attr(&node.attrs) {
            return;
        }
        if let Some((_, trait_path, _)) = &node.trait_
            && let Some(trait_seg) = trait_path.segments.last()
            && let Some(type_name) = self_type_name(&node.self_ty)
        {
            let mut methods = BTreeSet::new();
            for item in &node.items {
                if let syn::ImplItem::Fn(f) = item {
                    methods.insert(f.sig.ident.to_string());
                }
            }
            self.impls.push(DiscoveredImpl {
                trait_name: trait_seg.ident.to_string(),
                type_name,
                line: node.impl_token.span.start().line,
                methods,
            });
        }
    }
}

/// Extracts all non-unit-test `impl <Trait> for <Type>` blocks from `src` (fail-closed).
pub(crate) fn discover_trait_impls(src: &Source) -> Res<Vec<DiscoveredImpl>> {
    let file = parse_syn_file(src)?;
    let mut visitor = TraitImplVisitor { impls: Vec::new() };
    visitor.visit_file(&file);
    Ok(visitor.impls)
}

struct TraitDefVisitor<'a> {
    target: &'a str,
    methods: Option<BTreeSet<String>>,
}

impl<'ast> Visit<'ast> for TraitDefVisitor<'_> {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if is_unit_test_attr(&node.attrs) {
            return;
        }
        visit::visit_item_mod(self, node);
    }

    fn visit_item_trait(&mut self, node: &'ast syn::ItemTrait) {
        if is_unit_test_attr(&node.attrs) {
            return;
        }
        if node.ident == self.target {
            let mut methods = BTreeSet::new();
            for item in &node.items {
                if let syn::TraitItem::Fn(f) = item {
                    methods.insert(f.sig.ident.to_string());
                }
            }
            self.methods = Some(methods);
        }
    }
}

/// Extracts every method name (required and defaulted) defined on `trait <trait_name>` in `src`.
pub(crate) fn trait_methods_in_source(src: &Source, trait_name: &str) -> Res<BTreeSet<String>> {
    let file = parse_syn_file(src)?;
    let mut visitor = TraitDefVisitor {
        target: trait_name,
        methods: None,
    };
    visitor.visit_file(&file);
    visitor.methods.ok_or_else(|| {
        format!(
            "{}: trait `{trait_name}` definition not found (moved? update trait_rules.rs)",
            src.rel
        )
    })
}

/// Fixture helper: reports the `impl` line for any `impl <trait_name> for <Type>` in `src` whose
/// `Type` is not in `enrolled_types`.
pub(crate) fn check_trait_impls_in_source(
    src: &Source,
    trait_name: &str,
    enrolled_types: &[&str],
) -> Res<BTreeSet<usize>> {
    let impls = discover_trait_impls(src)?;
    Ok(impls
        .into_iter()
        .filter(|i| i.trait_name == trait_name && !enrolled_types.contains(&i.type_name.as_str()))
        .map(|i| i.line)
        .collect())
}

/// Fixture & live helper: verifies `impl <trait_name> for <wrapper_type>` explicitly implements
/// every method defined on `trait <trait_name>` (minus `allowed_omissions`), returning missing
/// method names (or errors if `allowed_omissions` is stale).
pub(crate) fn check_wrapper_forwarding_in_source(
    trait_src: &Source,
    trait_name: &str,
    impl_src: &Source,
    wrapper_type: &str,
    allowed_omissions: &[&str],
) -> Res<Vec<String>> {
    let required = trait_methods_in_source(trait_src, trait_name)?;
    let impls = discover_trait_impls(impl_src)?;
    let found = impls
        .into_iter()
        .find(|i| i.trait_name == trait_name && i.type_name == wrapper_type)
        .ok_or_else(|| {
            format!(
                "{}: wrapper `impl {trait_name} for {wrapper_type}` not found (moved? update trait_rules.rs)",
                impl_src.rel
            )
        })?;

    for &omitted in allowed_omissions {
        if !required.contains(omitted) {
            return Err(format!(
                "{}: stale wrapper omission `{omitted}` on `{wrapper_type}` (not a method of `{trait_name}`)",
                impl_src.rel
            ));
        }
        if found.methods.contains(omitted) {
            return Err(format!(
                "{}: stale wrapper omission `{omitted}` on `{wrapper_type}` (method IS implemented; remove from omission list)",
                impl_src.rel
            ));
        }
    }

    let missing: Vec<String> = required
        .into_iter()
        .filter(|m| !found.methods.contains(m) && !allowed_omissions.contains(&m.as_str()))
        .collect();
    Ok(missing)
}

/// Declarative conformance enrollment spec for a regulated contract trait (`ADR-0119`).
pub(super) struct TraitConformanceSpec {
    pub(super) trait_name: &'static str,
    /// Relative paths of conformance test files that exercise the enrolled implementations.
    pub(super) suite_files: &'static [&'static str],
    /// `(relative_impl_file, type_name)` pairs enrolled in `suite_files`.
    pub(super) enrolled: &'static [(&'static str, &'static str)],
    /// `(relative_impl_file, type_name, reason)` pairs explicitly exempted from the suite.
    pub(super) exempt: &'static [(&'static str, &'static str, &'static str)],
}

/// Declarative forwarding completeness spec for a delegating wrapper type (`ADR-0119`).
pub(super) struct WrapperForwardingSpec {
    pub(super) trait_file: &'static str,
    pub(super) trait_name: &'static str,
    pub(super) wrapper_file: &'static str,
    pub(super) wrapper_type: &'static str,
    pub(super) allowed_omissions: &'static [&'static str],
}

/// Regulated contract traits enforced by `cargo xtask check-disallowed` (`ADR-0119`).
///
/// Additional trait families are enrolled as each parameterized contract suite lands.
pub(super) const REGULATED_TRAITS: &[TraitConformanceSpec] = &[
    TraitConformanceSpec {
        trait_name: "Vfs",
        suite_files: &[
            "crates/rizzdb-log/tests/suite/vfs_contract.rs",
            "crates/rizzdb-store/src/checked_vfs.rs",
        ],
        enrolled: &[
            ("crates/rizzdb-log/src/vfs.rs", "StdVfs"),
            ("crates/rizzdb-log/src/sim/mod.rs", "SimVfs"),
            ("crates/rizzdb-log/src/vfs.rs", "ReadOnlyOverlayVfs"),
            ("crates/rizzdb-store/src/checked_vfs.rs", "CheckedVfs"),
            ("crates/rizzdb-log/src/testing/mem_vfs.rs", "LoomVfs"),
        ],
        exempt: &[],
    },
    TraitConformanceSpec {
        trait_name: "Clock",
        suite_files: &[
            "crates/rizzdb-txn/tests/fast/seam_contracts.rs",
            "crates/rizzdb-txn/src/executor/sim.rs",
            "crates/rizzdb-bench/src/sim.rs",
        ],
        enrolled: &[
            ("crates/rizzdb-sync/src/clock.rs", "SystemClock"),
            ("crates/rizzdb-sync/src/clock.rs", "SimClock"),
            ("crates/rizzdb-txn/src/executor/sim.rs", "SimTime"),
            ("crates/rizzdb-txn/src/testing.rs", "SimHaltClock"),
            ("crates/rizzdb-bench/src/sim.rs", "SimAutoClock"),
        ],
        exempt: &[],
    },
    TraitConformanceSpec {
        trait_name: "Executor",
        suite_files: &[
            "crates/rizzdb-txn/tests/fast/seam_contracts.rs",
            "crates/rizzdb-txn/src/executor/sim.rs",
        ],
        enrolled: &[
            ("crates/rizzdb-txn/src/executor/pool.rs", "WorkerPool"),
            ("crates/rizzdb-txn/src/executor/seeded.rs", "SeededExecutor"),
            ("crates/rizzdb-txn/src/executor/sim.rs", "SimExecutor"),
        ],
        exempt: &[],
    },
    TraitConformanceSpec {
        trait_name: "EventSink",
        suite_files: &["crates/rizzdb-txn/tests/fast/seam_contracts.rs"],
        enrolled: &[("crates/rizzdb-txn/src/events.rs", "StderrSink")],
        exempt: &[],
    },
    TraitConformanceSpec {
        trait_name: "BlobReader",
        suite_files: &[
            "crates/rizzdb-core/src/blob.rs",
            "crates/rizzdb-log/src/blob.rs",
        ],
        enrolled: &[
            ("crates/rizzdb-log/src/blob.rs", "VfsBlobReader"),
            ("crates/rizzdb-core/src/blob.rs", "BudgetedBlobReader"),
        ],
        exempt: &[],
    },
    TraitConformanceSpec {
        trait_name: "Resources",
        suite_files: &[
            "crates/rizzdb-core/src/ctx.rs",
            "crates/rizzdb-txn/src/txn/commit.rs",
            "crates/rizzdb-txn/src/txn/mod.rs",
            "crates/rizzdb-txn/src/verify/mod.rs",
            "crates/rizzdb-exec/src/ctx.rs",
            "crates/rizzdb-query/tests/fast/resources_contract.rs",
        ],
        enrolled: &[
            ("crates/rizzdb-core/src/ctx.rs", "Unmetered"),
            ("crates/rizzdb-core/src/ctx.rs", "OnIndexCancelResources"),
            (
                "crates/rizzdb-txn/src/txn/commit_chunked.rs",
                "TxnSpillResources",
            ),
            ("crates/rizzdb-txn/src/txn/mod.rs", "EnumOverlayResources"),
            ("crates/rizzdb-txn/src/verify/mod.rs", "VerifyResources"),
            ("crates/rizzdb-exec/src/ctx.rs", "QueryCtxBudget"),
            ("crates/rizzdb-exec/src/ctx.rs", "QueryCtx"),
            ("crates/rizzdb-exec/src/ctx.rs", "SoftResources"),
            ("crates/rizzdb-query/src/budget.rs", "Statement"),
            ("crates/rizzdb-query/src/budget.rs", "QueryMemoryPool"),
        ],
        exempt: &[],
    },
    TraitConformanceSpec {
        trait_name: "Charge",
        suite_files: &["crates/rizzdb-query/tests/fast/resources_contract.rs"],
        enrolled: &[
            ("crates/rizzdb-exec/src/agg.rs", "Reservation"),
            ("crates/rizzdb-exec/src/agg.rs", "SoftCharge"),
        ],
        exempt: &[],
    },
    TraitConformanceSpec {
        trait_name: "LockModeOps",
        suite_files: &["crates/rizzdb-txn/src/lock_table.rs"],
        enrolled: &[
            ("crates/rizzdb-txn/src/lock_table.rs", "LockMode"),
            ("crates/rizzdb-txn/src/lock_table.rs", "TableLockMode"),
        ],
        exempt: &[],
    },
    TraitConformanceSpec {
        trait_name: "SegmentDelta",
        suite_files: &["crates/rizzdb-index/src/segment/tests.rs"],
        enrolled: &[
            ("crates/rizzdb-index/src/segment/delta.rs", "BitmapDelta"),
            (
                "crates/rizzdb-index/src/segment/json_bitmap/mod.rs",
                "JsonBitmapDelta",
            ),
            (
                "crates/rizzdb-index/src/segment/fulltext/mod.rs",
                "FtsDelta",
            ),
        ],
        exempt: &[],
    },
    TraitConformanceSpec {
        trait_name: "SegmentReader",
        suite_files: &["crates/rizzdb-index/src/segment/tests.rs"],
        enrolled: &[
            (
                "crates/rizzdb-index/src/segment/bitmap.rs",
                "BitmapSegmentReader",
            ),
            (
                "crates/rizzdb-index/src/segment/json_bitmap/format.rs",
                "JsonBitmapSegmentReader",
            ),
            (
                "crates/rizzdb-index/src/segment/fulltext/format/reader.rs",
                "FtsSegmentReader",
            ),
        ],
        exempt: &[],
    },
    TraitConformanceSpec {
        trait_name: "SegmentCache",
        suite_files: &[
            "crates/rizzdb-index/src/segment/tests.rs",
            "crates/rizzdb-txn/src/seg_store/contract_tests.rs",
        ],
        enrolled: &[
            (
                "crates/rizzdb-index/src/segment/cache.rs",
                "NoopSegmentCache",
            ),
            ("crates/rizzdb-seg/src/lib.rs", "BlockCacheAdapter"),
        ],
        exempt: &[],
    },
    TraitConformanceSpec {
        trait_name: "SegmentFamily",
        suite_files: &["crates/rizzdb-txn/src/seg_store/contract_tests.rs"],
        enrolled: &[
            ("crates/rizzdb-txn/src/bitmap_segments.rs", "BitmapFamily"),
            ("crates/rizzdb-txn/src/json_bitmap.rs", "JsonBitmapFamily"),
            ("crates/rizzdb-txn/src/fts.rs", "FtsFamily"),
        ],
        exempt: &[],
    },
    TraitConformanceSpec {
        trait_name: "DerivedIndexStore",
        suite_files: &["crates/rizzdb-txn/src/seg_store/contract_tests.rs"],
        enrolled: &[("crates/rizzdb-seg/src/lib.rs", "SegmentedIndexStore")],
        exempt: &[],
    },
    TraitConformanceSpec {
        trait_name: "DocLenVisitor",
        suite_files: &["crates/rizzdb-index/src/segment/fulltext/eval/tests.rs"],
        enrolled: &[
            (
                "crates/rizzdb-index/src/segment/fulltext/eval/wand.rs",
                "MonotoneVisitor",
            ),
            (
                "crates/rizzdb-index/src/segment/fulltext/eval/score.rs",
                "MultiTermVisitor",
            ),
        ],
        exempt: &[],
    },
    TraitConformanceSpec {
        trait_name: "TableReader",
        suite_files: &[
            "crates/rizzdb-txn/src/testing.rs",
            "crates/rizzdb-store/src/lsm/tests.rs",
        ],
        enrolled: &[
            ("crates/rizzdb-store/src/lsm/read/mod.rs", "LsmAuthority"),
            ("crates/rizzdb-store/src/reference.rs", "RefAuthority"),
            ("crates/rizzdb-txn/src/table.rs", "EphemeralTable"),
            ("crates/rizzdb-txn/src/testing.rs", "FaultyTable"),
        ],
        exempt: &[],
    },
    TraitConformanceSpec {
        trait_name: "ApplySink",
        suite_files: &[
            "crates/rizzdb-txn/src/testing.rs",
            "crates/rizzdb-store/src/lsm/tests.rs",
        ],
        enrolled: &[
            ("crates/rizzdb-store/src/lsm/apply.rs", "LsmAuthority"),
            ("crates/rizzdb-store/src/reference.rs", "RefAuthority"),
            ("crates/rizzdb-txn/src/table.rs", "EphemeralTable"),
            ("crates/rizzdb-txn/src/testing.rs", "FaultyTable"),
        ],
        exempt: &[],
    },
    TraitConformanceSpec {
        trait_name: "Gc",
        suite_files: &[
            "crates/rizzdb-txn/src/testing.rs",
            "crates/rizzdb-store/src/lsm/tests.rs",
        ],
        enrolled: &[
            ("crates/rizzdb-store/src/lsm/retained.rs", "LsmAuthority"),
            ("crates/rizzdb-store/src/reference.rs", "RefAuthority"),
            ("crates/rizzdb-txn/src/table.rs", "EphemeralTable"),
            ("crates/rizzdb-txn/src/testing.rs", "FaultyTable"),
        ],
        exempt: &[],
    },
    TraitConformanceSpec {
        trait_name: "ReplayTarget",
        suite_files: &["crates/rizzdb-txn/src/recovery.rs"],
        enrolled: &[
            ("crates/rizzdb-log/src/recovery.rs", "FullStateTarget"),
            ("crates/rizzdb-txn/src/recovery.rs", "EngineReplay"),
        ],
        exempt: &[],
    },
    TraitConformanceSpec {
        trait_name: "CatalogView",
        suite_files: &["crates/rizzdb-log/src/history.rs"],
        enrolled: &[
            ("crates/rizzdb-log/src/meta.rs", "DurableMeta"),
            ("crates/rizzdb-log/src/state.rs", "DurableState"),
            ("crates/rizzdb-log/src/history.rs", "At"),
        ],
        exempt: &[],
    },
    TraitConformanceSpec {
        trait_name: "Storage",
        suite_files: &["crates/rizzdb-query/src/sql/catalog_storage.rs"],
        enrolled: &[
            ("crates/rizzdb-exec/src/storage.rs", "Txn"),
            (
                "crates/rizzdb-query/src/sql/catalog_storage.rs",
                "CatalogStorage",
            ),
        ],
        exempt: &[],
    },
    TraitConformanceSpec {
        trait_name: "Reader",
        suite_files: &["crates/rizzdb-query/src/sql/catalog_storage.rs"],
        enrolled: &[
            ("crates/rizzdb-query/src/reader.rs", "Txn"),
            (
                "crates/rizzdb-query/src/sql/pg_catalog/reader.rs",
                "CatalogReader",
            ),
        ],
        exempt: &[],
    },
    TraitConformanceSpec {
        trait_name: "HistoryTarget",
        suite_files: &["crates/rizzdb-txn/tests/fast/history_target_contract.rs"],
        enrolled: &[
            ("tests/model/src/history.rs", "Model"),
            ("crates/rizzdb-txn/tests/common/mod.rs", "EngineTarget"),
        ],
        exempt: &[],
    },
];

/// Delegating wrappers required to explicitly forward every method of their wrapped trait
/// (`ADR-0119`), preventing silent inheritance of no-op defaults.
pub(super) const FORWARDING_WRAPPERS: &[WrapperForwardingSpec] = &[
    WrapperForwardingSpec {
        trait_file: "crates/rizzdb-log/src/vfs.rs",
        trait_name: "Vfs",
        wrapper_file: "crates/rizzdb-store/src/checked_vfs.rs",
        wrapper_type: "CheckedVfs",
        allowed_omissions: &[],
    },
    WrapperForwardingSpec {
        trait_file: "crates/rizzdb-log/src/vfs.rs",
        trait_name: "VfsFile",
        wrapper_file: "crates/rizzdb-store/src/checked_vfs.rs",
        wrapper_type: "CheckedFile",
        // `is_empty` is a pure derived default calling `self.len()? == 0`.
        allowed_omissions: &["is_empty"],
    },
    WrapperForwardingSpec {
        trait_file: "crates/rizzdb-log/src/vfs.rs",
        trait_name: "VfsReadFile",
        wrapper_file: "crates/rizzdb-store/src/checked_vfs.rs",
        wrapper_type: "CheckedReadFile",
        // `is_empty` / `read_all` are pure derived defaults calling `len()` / `read_at()`.
        allowed_omissions: &["is_empty", "read_all"],
    },
    WrapperForwardingSpec {
        trait_file: "crates/rizzdb-core/src/blob.rs",
        trait_name: "BlobReader",
        wrapper_file: "crates/rizzdb-core/src/blob.rs",
        wrapper_type: "BudgetedBlobReader",
        allowed_omissions: &[],
    },
    WrapperForwardingSpec {
        trait_file: "crates/rizzdb-core/src/ctx.rs",
        trait_name: "Resources",
        wrapper_file: "crates/rizzdb-exec/src/ctx.rs",
        wrapper_type: "SoftResources",
        allowed_omissions: &[],
    },
    WrapperForwardingSpec {
        trait_file: "crates/rizzdb-core/src/ctx.rs",
        trait_name: "Resources",
        wrapper_file: "crates/rizzdb-core/src/ctx.rs",
        wrapper_type: "OnIndexCancelResources",
        allowed_omissions: &[],
    },
    WrapperForwardingSpec {
        trait_file: "crates/rizzdb-core/src/ctx.rs",
        trait_name: "Resources",
        wrapper_file: "crates/rizzdb-txn/src/txn/mod.rs",
        wrapper_type: "EnumOverlayResources",
        allowed_omissions: &[],
    },
    WrapperForwardingSpec {
        trait_file: "crates/rizzdb-core/src/ctx.rs",
        trait_name: "Resources",
        wrapper_file: "crates/rizzdb-txn/src/txn/commit_chunked.rs",
        wrapper_type: "TxnSpillResources",
        allowed_omissions: &[],
    },
    WrapperForwardingSpec {
        trait_file: "crates/rizzdb-store/src/table.rs",
        trait_name: "TableReader",
        wrapper_file: "crates/rizzdb-txn/src/testing.rs",
        wrapper_type: "FaultyTable",
        allowed_omissions: &[],
    },
    WrapperForwardingSpec {
        trait_file: "crates/rizzdb-store/src/table.rs",
        trait_name: "ApplySink",
        wrapper_file: "crates/rizzdb-txn/src/testing.rs",
        wrapper_type: "FaultyTable",
        // Pure derived defaults calling `set_index_complete_at` / `index_complete_since`.
        allowed_omissions: &["set_index_complete", "index_complete"],
    },
    WrapperForwardingSpec {
        trait_file: "crates/rizzdb-store/src/table.rs",
        trait_name: "Gc",
        wrapper_file: "crates/rizzdb-txn/src/testing.rs",
        wrapper_type: "FaultyTable",
        allowed_omissions: &[],
    },
    WrapperForwardingSpec {
        trait_file: "crates/rizzdb-exec/src/storage.rs",
        trait_name: "Storage",
        wrapper_file: "crates/rizzdb-query/src/sql/catalog_storage.rs",
        wrapper_type: "CatalogStorage",
        allowed_omissions: &[],
    },
    WrapperForwardingSpec {
        trait_file: "crates/rizzdb-query/src/reader.rs",
        trait_name: "Reader",
        wrapper_file: "crates/rizzdb-query/src/sql/pg_catalog/reader.rs",
        wrapper_type: "CatalogReader",
        // Pure derived defaults calling `self.as_txn()`.
        allowed_omissions: &["statement", "sequence_accessor"],
    },
];

/// Verifies every spec in [`REGULATED_TRAITS`] against all discovered impls in `sources`.
pub(super) fn verify_regulated_traits(
    root: &Path,
    sources: &[std::rc::Rc<Source>],
) -> Res<(usize, usize)> {
    let mut by_trait: BTreeMap<String, Vec<(String, String, usize)>> = BTreeMap::new();
    for src in sources {
        for imp in discover_trait_impls(src)? {
            by_trait.entry(imp.trait_name).or_default().push((
                src.rel.clone(),
                imp.type_name,
                imp.line,
            ));
        }
    }

    let mut errors = Vec::new();
    let mut enrolled_total = 0usize;

    for spec in REGULATED_TRAITS {
        let mut suite_texts = Vec::with_capacity(spec.suite_files.len());
        for &rel in spec.suite_files {
            let p = root.join(rel);
            let text = std::fs::read_to_string(&p)
                .map_err(|e| format!("trait `{}` suite file {rel}: {e}", spec.trait_name))?;
            suite_texts.push((rel, text));
        }

        let live = by_trait
            .get(spec.trait_name)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        // 1. Every live impl must be enrolled or explicitly exempted.
        for (rel, ty, line) in live {
            let is_enrolled = spec
                .enrolled
                .iter()
                .any(|&(f, t)| f == rel.as_str() && t == ty.as_str());
            let is_exempt = spec
                .exempt
                .iter()
                .any(|&(f, t, _)| f == rel.as_str() && t == ty.as_str());
            if !is_enrolled && !is_exempt {
                errors.push(format!(
                    "{rel}:{line}: unregistered `impl {} for {ty}` — enroll in its conformance suite and tools/xtask/src/lint/trait_rules.rs (ADR-0119)",
                    spec.trait_name
                ));
            }
        }

        // 2. Every enrolled entry must exist in live code AND be referenced in a suite file.
        for &(rel, ty) in spec.enrolled {
            enrolled_total += 1;
            let exists = live
                .iter()
                .any(|(f, t, _)| f.as_str() == rel && t.as_str() == ty);
            if !exists {
                errors.push(format!(
                    "stale enrolled impl `{ty}` for `{}` in {rel} (not found; update trait_rules.rs)",
                    spec.trait_name
                ));
            }
            let referenced = suite_texts.iter().any(|(_, text)| text.contains(ty));
            if !referenced {
                errors.push(format!(
                    "enrolled impl `{ty}` for `{}` is not referenced in any suite file ({:?})",
                    spec.trait_name, spec.suite_files
                ));
            }
        }

        // 3. Every exempt entry must still correspond to a live impl (no stale exemptions).
        for &(rel, ty, _) in spec.exempt {
            let exists = live
                .iter()
                .any(|(f, t, _)| f.as_str() == rel && t.as_str() == ty);
            if !exists {
                errors.push(format!(
                    "stale exempt impl `{ty}` for `{}` in {rel} (not found; remove from trait_rules.rs)",
                    spec.trait_name
                ));
            }
        }
    }

    if errors.is_empty() {
        Ok((REGULATED_TRAITS.len(), enrolled_total))
    } else {
        Err(format!(
            "trait conformance registry violations (ADR-0119):\n{}",
            errors.join("\n")
        ))
    }
}
