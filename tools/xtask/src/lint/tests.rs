use super::*;
use std::collections::BTreeSet;
use std::path::Path;

fn lines(rule: Rule<'_>, rel: &str, text: &str) -> Vec<usize> {
    rule(&Source::from_rust(rel, text).unwrap())
        .into_iter()
        .collect()
}

/// Every fixture: the rule reports exactly the marked lines (what a run checks first).
#[test]
fn every_rule_reports_exactly_its_fixture_lines() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let lint = Lint::new(&root);
    let cases: &[(&str, &[&str], Rule<'_>)] = &[
        ("slot", &["slot/reads.rs"], &slot_reads),
        ("std-locks", &["locks/std_locks.rs"], &std_locks),
        ("dispatch", &["dispatch/types.rs"], &|s| {
            dispatch_uses(s, &CODEC_FNS)
        }),
        (
            "loom",
            &["loom/names.rs", "loom/gated_loom.rs"],
            &loom_names,
        ),
        ("bin-exe", &["bin_exe/uses.rs"], &bare_cargo_bin_exe),
        ("raw-parts", &["raw_parts/uses.rs"], &raw_parts_uses),
        (
            "canonical-semantics",
            &["semantics/canonical.rs"],
            &canonical_semantics,
        ),
        ("query-limits", &["limits/uses.rs"], &limit_uses),
        ("whole-reads", &["reads/whole.rs"], &whole_reads),
        (
            "budgeted-blob-reads",
            &["reads/unbudgeted_blobs.rs"],
            &unbudgeted_blob_reads,
        ),
        ("thread-locals", &["thread_locals/uses.rs"], &thread_locals),
        ("scope-rules", &["scope/rules.rs"], &scope_rules),
        ("tree", &["testing/tree.txt"], &tree_features),
        ("gates", &["testing/gates.rs"], &testing_gates),
        ("cfgs", &["testing/cfgs.rs"], &test_feature_cfgs),
        ("index-gates", &["index_gates/gates.rs"], &index_gates),
        ("model", &["model/uses.rs"], &model_uses),
        ("edges", &["deps/edges.txt"], &edge_lines),
        ("hidden", &["deps/hidden_calls.rs"], &hidden_calls),
        (
            "memory-methods",
            &["memory/methods.rs"],
            &memory_method_bans,
        ),
    ];
    for &(name, fixtures, rule) in cases {
        lint.fixture(name, fixtures, rule).unwrap();
    }
    let fallible_cases: &[(&str, &[&str], FallibleRule<'_>)] = &[
        (
            "byte-estimator-wildcards",
            &["memory/wildcards.rs"],
            &byte_estimator_wildcards,
        ),
        (
            "dynamic-alloc",
            &["memory/dynamic_alloc.rs"],
            &unbounded_dynamic_allocations,
        ),
        (
            "unmetered-decodes",
            &["memory/unmetered_decodes.rs"],
            &unmetered_decode_calls,
        ),
        (
            "disallowed-allows",
            &["disallowed_allows/uses.rs"],
            &disallowed_allow_attrs,
        ),
        (
            "forbidden-prod-lints",
            &["disallowed_allows/forbidden.rs"],
            &forbidden_prod_lint_attrs,
        ),
        ("trait-conformance", &["traits/conformance.rs"], &|src| {
            check_trait_impls_in_source(src, "RegulatedTrait", &["EnrolledImpl"])
        }),
        (
            "result-string-errors",
            &["errors/result_string.rs"],
            &result_string_errors,
        ),
        (
            "error-string-matching",
            &["errors/string_matching.rs"],
            &error_string_matching,
        ),
        (
            "error-classifier-wildcards",
            &["errors/classifier_wildcards.rs"],
            &error_classifier_wildcards,
        ),
        (
            "unranked-sync-locks",
            &["locks/unranked_sync.rs"],
            &unranked_sync_locks,
        ),
    ];
    for &(name, fixtures, rule) in fallible_cases {
        lint.fixture_fallible(name, fixtures, rule).unwrap();
    }
}

#[test]
fn syn_based_rules_fail_closed_on_parse_error() {
    let broken = Source::from_text("broken.rs", "fn unclosed( {");
    assert!(byte_estimator_wildcards(&broken).is_err());
    assert!(unbounded_dynamic_allocations(&broken).is_err());
    assert!(unmetered_decode_calls(&broken).is_err());
    assert!(disallowed_allow_attrs(&broken).is_err());
    assert!(forbidden_prod_lint_attrs(&broken).is_err());
    assert!(check_trait_impls_in_source(&broken, "T", &[]).is_err());
    assert!(result_string_errors(&broken).is_err());
    assert!(error_string_matching(&broken).is_err());
    assert!(error_classifier_wildcards(&broken).is_err());
    assert!(unranked_sync_locks(&broken).is_err());
}

#[test]
fn wrapper_forwarding_catches_omitted_default_methods() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let src = Source::rust(
        &root,
        &root.join("tests/fixtures/traits/wrapper_forwarding.rs"),
    )
    .unwrap();
    assert!(
        check_wrapper_forwarding_in_source(&src, "SampleSeam", &src, "GoodWrapper", &[])
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        check_wrapper_forwarding_in_source(&src, "SampleSeam", &src, "BadWrapper", &[]).unwrap(),
        vec!["defaulted_hint".to_owned(), "extra_default".to_owned()]
    );
    assert!(
        check_wrapper_forwarding_in_source(
            &src,
            "SampleSeam",
            &src,
            "BadWrapper",
            &["defaulted_hint", "extra_default"],
        )
        .unwrap()
        .is_empty()
    );
    // Stale omission (method is implemented on GoodWrapper) must fail closed.
    assert!(
        check_wrapper_forwarding_in_source(
            &src,
            "SampleSeam",
            &src,
            "GoodWrapper",
            &["defaulted_hint"],
        )
        .is_err()
    );
}

/// What reading tokens adds over reading lines: code in a macro's input, code split over
/// lines, and code after a test module.
#[test]
fn rules_see_macro_input_and_split_code() {
    assert_eq!(
        lines(
            &|s| dispatch_uses(s, &[]),
            "a.rs",
            "fn f() {\n    assert!(matches!(t, DataType\n        ::Date));\n}"
        ),
        [3]
    );
    assert_eq!(
        lines(
            &slot_reads,
            "a.rs",
            "fn f() {\n    dbg!(row\n        .values()\n        [0]);\n}"
        ),
        [3]
    );
    assert_eq!(
        lines(
            &slot_reads,
            "a.rs",
            "#[cfg(test)]\nmod tests {\n    fn t() { r.values()[0]; }\n}\nfn after() { r.values()[1]; }"
        ),
        [5]
    );
    assert_eq!(
        lines(
            &raw_parts_uses,
            "a.rs",
            "fn f() { vec![c.raw_parts_mut()]; }"
        ),
        [1]
    );
    assert_eq!(
        lines(
            &std_locks,
            "a.rs",
            "use std::sync::Mutex;\nfn f() {\n    let _ = vec![Mutex\n        ::new(1)];\n}"
        ),
        [3]
    );
}

#[test]
fn a_fixture_must_be_reported_exactly() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let lint = Lint::new(&root);
    // A rule that reports nothing, and a rule that reports an unmarked line, both fail.
    assert!(
        lint.fixture("slot", &["slot/reads.rs"], &|_| BTreeSet::new())
            .is_err()
    );
    assert!(
        lint.fixture("slot", &["slot/reads.rs"], &|s| {
            let mut all = slot_reads(s);
            all.insert(1);
            all
        })
        .is_err()
    );
}

#[test]
fn lock_reexports_are_exact() {
    let check = |rel: &str, text: &str| lock_reexports(&Source::from_rust(rel, text).unwrap());
    let six = "pub use rizzdb_sync::locks::{\n    BUCKETS, LockClass, LockStats, LockStatsSnapshot, WORK_BOUND, rank};";
    assert_eq!(check("crates/rizzdb-txn/src/locks.rs", six), (vec![], true));
    assert_eq!(
        check(
            "crates/rizzdb-txn/src/lib.rs",
            "pub use rizzdb_sync::locks::WaitHistogram;"
        ),
        (vec![], true)
    );
    // The same statement in another file, one name more, and a brace group naming `locks`.
    assert_eq!(check("crates/rizzdb-txn/src/other.rs", six).0.len(), 1);
    assert_eq!(
        check(
            "crates/rizzdb-txn/src/lib.rs",
            "pub use rizzdb_sync::locks::{WaitHistogram, Timed};"
        )
        .0
        .len(),
        1
    );
    assert_eq!(
        check(
            "crates/rizzdb-txn/src/lib.rs",
            "pub use ::rizzdb_sync::{locks, x};"
        )
        .0
        .len(),
        1
    );
    // Not a re-export of the locks, and not `pub`.
    assert_eq!(
        check(
            "crates/rizzdb-txn/src/lib.rs",
            "pub use rizzdb_sync::section::X; use rizzdb_sync::locks::Y;"
        ),
        (vec![], false)
    );
}

#[test]
fn words_have_boundaries() {
    assert!(has_word("a rizzdb-sync b", "rizzdb-sync", "-"));
    assert!(!has_word("rizzdb-sync-x", "rizzdb-sync", "-"));
    assert!(!has_word("my_unsafe", "unsafe", ""));
    assert!(has_word("x(unsafe)", "unsafe", ""));
}

#[test]
fn unsafe_words_ignores_strings_and_comments_and_flags_code() {
    let code = r##"
// unsafe and unsafe_code in a comment are ignored
/// doc comment mentioning unsafe_code
fn ok() {
let _a = "unsafe page_path rejected";
let _b = r#"allow(unsafe_code)"#;
}
#[allow(unsafe_code)]
fn bad_attr() {}
unsafe fn bad_fn() {}
fn bad_block() { unsafe {} }
macro_rules! bad_mac { () => { unsafe {} }; }
"##;
    let src = Source::from_rust("sample.rs", code).unwrap();
    assert_eq!(
        unsafe_words(&src),
        BTreeSet::from([8, 10, 11, 12]),
        "expected only code/attribute/macro lines to be flagged"
    );
}

#[test]
fn hidden_calls_scopes_cancel_to_non_query_calls() {
    let code = r#"
fn ok(ctx: &ExecCtx, cancel_token: &CancelToken, guard: &BudgetGuard) {
    let _ = ctx.cancel;
    let _ = self.cancel;
    CancelToken::cancel(cancel_token);
    ExecCtx::cancel(ctx);
    ctx.cancel();
    cancel_token.cancel();
    guard.cancel();
}
fn bad(sub: &S) {
    sub.cancel();
    S::cancel(sub);
    get_sub().cancel();
}
"#;
    assert_eq!(
        lines(&hidden_calls, "crates/rizzdb-query/src/sample.rs", code),
        vec![12, 13, 14]
    );
}

#[test]
fn memory_accounting_rules_handle_multiline_nested_and_marker_cases() {
    let method_code = r#"
fn bad(m: &MemoryManager, g: &mut MemoryGuard) {
    let _ = MemoryManager
        ::unlimited();
    let _ = m
        .reserve_mandatory(MemoryClass::Cache, 8);
    // mem-mandatory: startup WAL replay
    let _ = m
        .reserve_mandatory(MemoryClass::MaintenanceRecovery, 8);
    g.resize_mandatory(16);
}
"#;
    assert_eq!(
        lines(
            &memory_method_bans,
            "crates/rizzdb-txn/src/sample.rs",
            method_code
        ),
        vec![4, 6, 10]
    );

    let wild_code = r#"
fn heap_bytes(x: &E) -> u64 {
    match x {
        E::A | _ => 0,
    }
}
fn parse_bytes(b: &[u8]) -> Result<u8, ()> {
    match b.len() {
        0 => Err(()),
        _ => Ok(b[0]),
    }
}
"#;
    assert_eq!(
        byte_estimator_wildcards(
            &Source::from_rust("crates/rizzdb-core/src/sample.rs", wild_code).unwrap()
        )
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>(),
        vec![4]
    );

    let dyn_code = r#"
fn dyn_cases(n: usize, rows: &[u8], pool: &Pool, mem: &mut Mem) -> Result<(), ()> {
    let _ = vec![1, 2, n];
    let _ = vec![0u8; n];
    let _ = String::with_capacity(n);
    let mut v = Vec::new();
    v.resize(n, 0);
    v.resize_with(n, Default::default);
    v.reserve(n);
    v.reserve_exact(n);
    let _ = pool.reserve(n)?;
    mem.resize(n)?;
    let _ = vec![0u8; rows.len()];
    // alloc-bounded: pre-checked
    let _ = vec![0u8; n];
    Ok(())
}
"#;
    assert_eq!(
        unbounded_dynamic_allocations(
            &Source::from_rust("crates/rizzdb-sql/src/sample.rs", dyn_code).unwrap()
        )
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>(),
        vec![4, 5, 7, 8, 9, 10]
    );
}

#[test]
fn unmetered_parse_pg_array_exempts_array_rs_only() {
    let code = r#"
fn helper(raw: &str) {
    let _ = parse_pg_array(raw);
}
"#;
    assert_eq!(
        unmetered_decode_calls(
            &Source::from_rust("crates/rizzdb-core/src/other.rs", code).unwrap()
        )
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>(),
        vec![3]
    );
    assert!(
        unmetered_decode_calls(
            &Source::from_rust("crates/rizzdb-core/src/array.rs", code).unwrap()
        )
        .unwrap()
        .is_empty()
    );
}

#[test]
fn unmetered_decode_calls_catches_macros_renames_and_fn_items() {
    let code = r#"
use rizzdb_core::array::parse_pg_array as p;
use rizzdb_core::JsonTape as J;
top_macro!(parse_pg_array(raw));
fn f(raw: &str, arr: &ArrayVal) {
    stmt_macro!(parse_pg_array(raw));
    stmt_macro!(JsonTape::parse(raw));
    stmt_macro!(arr.decode_values());
    let _ = (parse_pg_array)(raw);
    let _ = [raw].into_iter().map(parse_pg_array);
    let _ = [raw].into_iter().map(JsonTape::parse);
    let _ = [arr].into_iter().map(ArrayVal::decode_values);
}
#[cfg(test)]
use rizzdb_core::array::parse_pg_array as test_p;
#[cfg(test)]
top_macro!(parse_pg_array(raw));
"#;
    assert_eq!(
        unmetered_decode_calls(
            &Source::from_rust("crates/rizzdb-exec/src/sample.rs", code).unwrap()
        )
        .unwrap()
        .into_iter()
        .collect::<Vec<_>>(),
        vec![2, 3, 4, 6, 7, 8, 9, 10, 11, 12]
    );
}
