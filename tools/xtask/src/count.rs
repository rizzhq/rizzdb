//! `cargo xtask count-lines`: the Rust lines under `crates/` that are neither blank nor
//! comment-only (a line whose first non-blank characters are `//`), per crate and in total, in
//! three classes (Phase 29a spec, "Line count"; the classification was fixed at that phase's
//! first commit):
//!
//! - test: every file under a crate's `tests/` directory; the files in [`TEST_FILES`], which
//!   are reachable only through a `mod` under `cfg(test)` or `cfg(loom)`; and inline test
//!   modules: a `mod name { ... }` at any depth with a `#[cfg(...)]` whose predicate names
//!   `test` or `loom` outside `not(...)` (so not `feature = "testing"`, not `not(test)`),
//!   counted from that attribute's line to the closing brace.
//! - support: the files in [`SUPPORT_FILES`], which Phase 29a gates behind the `testing`
//!   feature. A file split out later from a counted file, holding only `testing`-gated code,
//!   is listed in its commit.
//! - production: everything else.
//!
//! Only files tracked by git are counted, from the working tree. Errors (nothing is printed):
//! a listed file that git does not track; a tracked file missing from the working tree; a file
//! under `crates/*/src` that looks like a test file (named `*tests.rs` or `*_loom.rs`, under a
//! `loom_*/` or a `tests/` directory, or under the module directory of a listed test file) and
//! is not listed; a file that is not Rust tokens.

use crate::tokens::{Tok, attr_args, direct, items, lex, named, names_outside_not};
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;
use std::process::Command;

/// Test files under `crates/*/src`.
const TEST_FILES: &[&str] = &[
    "crates/rizzdb-exec/src/tests.rs",
    "crates/rizzdb-log/src/checkpoint/edit_log_tests.rs",
    "crates/rizzdb-log/src/checkpoint/edit_log_tests/crash_points.rs",
    "crates/rizzdb-log/src/checkpoint/v2_tests.rs",
    "crates/rizzdb-log/src/manifest/edit_tests.rs",
    "crates/rizzdb-log/src/manifest/tests.rs",
    "crates/rizzdb-lsm/src/colblock/tests.rs",
    "crates/rizzdb-lsm/src/encoding/tests/codecs_and_json.rs",
    "crates/rizzdb-lsm/src/encoding/tests/fused_select.rs",
    "crates/rizzdb-lsm/src/encoding/tests/mod.rs",
    "crates/rizzdb-query/src/exec_kernel_tests.rs",
    "crates/rizzdb-index/src/file_tests.rs",
    "crates/rizzdb-index/src/fts/tests.rs",
    "crates/rizzdb-txn/src/checkpoint_capture_tests.rs",
    "crates/rizzdb-txn/src/close_loom.rs",
    "crates/rizzdb-txn/src/close_tests.rs",
    "crates/rizzdb-txn/src/executor/pool_loom.rs",
    "crates/rizzdb-txn/src/executor/pool_tests.rs",
    "crates/rizzdb-txn/src/index/loom_tests.rs",
    "crates/rizzdb-txn/src/index/tests/banded_and_install.rs",
    "crates/rizzdb-txn/src/index/tests/faults_and_freshness.rs",
    "crates/rizzdb-txn/src/index/tests/histories.rs",
    "crates/rizzdb-txn/src/index/tests/mod.rs",
    "crates/rizzdb-txn/src/index/tests/prune.rs",
    "crates/rizzdb-txn/src/index_file_engine_tests.rs",
    "crates/rizzdb-txn/src/lib_tests.rs",
    "crates/rizzdb-txn/src/loom_read_guard/index.rs",
    "crates/rizzdb-txn/src/loom_read_guard/mod.rs",
    "crates/rizzdb-txn/src/lsm/colscan_tests.rs",
    "crates/rizzdb-txn/src/lsm/publish/loom_tests.rs",
    "crates/rizzdb-txn/src/lsm/tests.rs",
    "crates/rizzdb-txn/src/pipeline_loom.rs",
    "crates/rizzdb-txn/src/shuttle_tests.rs",
    "crates/rizzdb-txn/src/sim_history_tests.rs",
    "crates/rizzdb-txn/src/sync_tests.rs",
];

/// Files whose code is behind the `testing` feature.
const SUPPORT_FILES: &[&str] = &[
    "crates/rizzdb-index/src/testing.rs",
    "crates/rizzdb-index/src/testing/fixture.rs",
    "crates/rizzdb-log/src/state.rs",
    "crates/rizzdb-log/src/testing.rs",
    "crates/rizzdb-log/src/testing/full_state.rs",
    "crates/rizzdb-lsm/src/colscan/merge_all.rs",
    "crates/rizzdb-txn/src/ordered/probe.rs",
    "crates/rizzdb-txn/src/testing.rs",
    "crates/rizzdb-txn/src/testing/fuzz.rs",
];

/// The line ranges (1-based, inclusive) of the inline test modules in `range`.
fn test_modules(toks: &[Tok], range: Range<usize>, out: &mut Vec<(usize, usize)>) {
    for item in items(toks, range) {
        let cfg = item.attrs.iter().find(|attr| {
            attr_args(toks, attr, "cfg").is_some_and(|args| {
                names_outside_not(toks, args.clone(), "test")
                    || names_outside_not(toks, args.clone(), "loom")
                    || names_outside_not(toks, args, "shuttle")
            })
        });
        let groups: Vec<usize> = direct(toks, item.body.clone())
            .into_iter()
            .filter(|&i| toks[i].close().is_some())
            .collect();
        if let (Some(cfg), Some(_), Some(&open)) = (
            cfg,
            named(toks, &item, "mod"),
            groups.iter().find(|&&i| toks[i].opens('{').is_some()),
        ) {
            // `#[` is two tokens before the attribute's contents.
            let close = toks[open].close().unwrap_or(open);
            out.push((toks[cfg.start - 2].line, toks[close].line));
            continue;
        }
        for open in groups {
            test_modules(toks, open + 1..toks[open].close().unwrap_or(open), out);
        }
    }
}

/// The code lines of a file: `(outside inline test modules, inside them)`.
fn count_file(text: &str) -> Result<(usize, usize), String> {
    let toks = lex(text)?;
    let mut modules = Vec::new();
    test_modules(&toks, 0..toks.len(), &mut modules);
    let (mut outer, mut inner) = (0, 0);
    for (n, line) in text.lines().enumerate() {
        let trimmed = line.trim_start_matches([' ', '\t']);
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        if modules
            .iter()
            .any(|&(first, last)| (first..=last).contains(&(n + 1)))
        {
            inner += 1;
        } else {
            outer += 1;
        }
    }
    Ok((outer, inner))
}

/// Counts `tracked` (paths relative to `root`, as `git ls-files` prints them) against the two
/// lists; the table, or the errors.
fn count_tree(
    root: &Path,
    tracked: &[String],
    test_files: &[&str],
    support_files: &[&str],
) -> Result<String, String> {
    let mut errors = Vec::new();
    let is_tracked = |file: &str| tracked.iter().any(|t| t == file);
    let mut test_dirs = Vec::new();
    for file in test_files {
        if !is_tracked(file) {
            errors.push(format!("listed test file is not tracked by git: {file}"));
        }
        let stem = file
            .strip_suffix("/mod.rs")
            .or_else(|| file.strip_suffix(".rs"))
            .unwrap_or(file);
        test_dirs.push(format!("{stem}/"));
    }
    for file in support_files {
        if !is_tracked(file) {
            errors.push(format!("listed support file is not tracked by git: {file}"));
        }
    }
    for file in tracked {
        if !root.join(file).is_file() {
            errors.push(format!(
                "tracked file missing from the working tree: {file}"
            ));
        }
        let parts: Vec<&str> = file.split('/').collect();
        if parts.len() < 4 || parts[2] != "src" || test_files.contains(&file.as_str()) {
            continue;
        }
        let (dirs, base) = (&parts[3..parts.len() - 1], parts[parts.len() - 1]);
        if base.ends_with("tests.rs")
            || base.ends_with("_loom.rs")
            || dirs.iter().any(|d| d.starts_with("loom_") || *d == "tests")
        {
            errors.push(format!("test file not in test_files: {file}"));
        } else if test_dirs.iter().any(|dir| file.starts_with(dir.as_str())) {
            errors.push(format!(
                "file under the module directory of a test file, not in test_files: {file}"
            ));
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }

    // Per crate: production, support, test.
    let mut crates: BTreeMap<&str, [usize; 3]> = BTreeMap::new();
    for file in tracked {
        let parts: Vec<&str> = file.split('/').collect();
        let text = std::fs::read_to_string(root.join(file))
            .map_err(|e| format!("cannot read {file}: {e}"))?;
        let (outer, inner) = count_file(&text).map_err(|e| format!("{file}: {e}"))?;
        let row = crates.entry(parts[1]).or_default();
        if parts.get(2) == Some(&"tests") || test_files.contains(&file.as_str()) {
            row[2] += outer + inner;
        } else {
            row[usize::from(support_files.contains(&file.as_str()))] += outer;
            row[2] += inner;
        }
    }
    let mut table = format!(
        "{:<14} {:>10} {:>10} {:>10}\n",
        "crate", "production", "support", "test"
    );
    let mut total = [0; 3];
    for (name, row) in &crates {
        table.push_str(&format!(
            "{name:<14} {:>10} {:>10} {:>10}\n",
            row[0], row[1], row[2]
        ));
        for (sum, n) in total.iter_mut().zip(row) {
            *sum += n;
        }
    }
    table.push_str(&format!(
        "{:<14} {:>10} {:>10} {:>10}\n",
        "total", total[0], total[1], total[2]
    ));
    Ok(table)
}

/// The table for the repository at `root`.
pub(crate) fn count_lines(root: &Path) -> Result<String, String> {
    let out = Command::new("git")
        .args([
            "-c",
            "core.quotePath=false",
            "ls-files",
            "--",
            "crates/*.rs",
        ])
        .current_dir(root)
        .output()
        .map_err(|e| format!("cannot run git ls-files: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git ls-files failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let tracked: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    count_tree(root, &tracked, TEST_FILES, SUPPORT_FILES)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const LIB: &str = "fn a() {}
#[cfg(test)]
mod tests {
    fn t() {}
}
#[cfg(feature = \"testing\")]
#[doc(hidden)]
pub mod oracle {
    fn o() {}
}
#[cfg(not(test))]
mod prod {
    fn p() {}
}
#[cfg(loom)]
mod model {
    fn l() {}
}
#[cfg(all(test, not(loom)))]
#[allow(dead_code)]
mod tests2 {
    fn t2() {}
}
#[cfg(any(feature = \"test\", not(all(test, loom))))]
mod other {}
#[cfg(test)]
fn helper() {}
";

    /// A scratch tree with the base files; `extra` adds `(path under crates/a/src, text)`.
    struct Tree {
        root: PathBuf,
        tracked: Vec<String>,
    }

    impl Tree {
        fn new(name: &str, extra: &[(&str, &str)]) -> Self {
            let root =
                std::env::temp_dir().join(format!("xtask-count-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let mut tree = Self {
                root,
                tracked: Vec::new(),
            };
            tree.add("crates/a/src/lib.rs", LIB);
            tree.add("crates/a/src/support.rs", "fn s() {}\n");
            tree.add("crates/a/src/listed_tests.rs", "fn t() {}\n");
            tree.add("crates/a/tests/it.rs", "fn i() {}\n");
            for (path, text) in extra {
                tree.add(&format!("crates/a/src/{path}"), text);
            }
            tree
        }

        fn add(&mut self, file: &str, text: &str) {
            let path = self.root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
            self.tracked.push(file.to_owned());
        }

        fn count_with(&self, test_files: &[&str]) -> Result<String, String> {
            count_tree(
                &self.root,
                &self.tracked,
                test_files,
                &["crates/a/src/support.rs"],
            )
        }

        /// The totals `[production, support, test]`.
        fn totals(&self) -> [usize; 3] {
            let table = self.count_with(&["crates/a/src/listed_tests.rs"]).unwrap();
            let last: Vec<usize> = table
                .lines()
                .last()
                .unwrap()
                .split_whitespace()
                .skip(1)
                .map(|n| n.parse().unwrap())
                .collect();
            [last[0], last[1], last[2]]
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn classes_and_the_cfg_predicate() {
        // Production 1 + 5 (oracle) + 4 (prod) + 2 (other) + 2 (helper); test 4 (tests) + 4
        // (model) + 5 (tests2) + the listed file + the integration test.
        let tree = Tree::new("classes", &[]);
        assert_eq!(tree.totals(), [14, 1, 15]);
        let table = tree.count_with(&["crates/a/src/listed_tests.rs"]).unwrap();
        assert_eq!(
            table.lines().next().unwrap(),
            "crate          production    support       test"
        );
        assert_eq!(
            table.lines().nth(1).unwrap(),
            "a                      14          1         15"
        );
    }

    #[test]
    fn attributes_before_a_test_module() {
        let test_lines = |text: &str| Tree::new("attrs", &[("attr.rs", text)]).totals();
        assert_eq!(
            test_lines("#[cfg(test)]\n#[allow(\n    dead_code,\n)]\nmod t {\n    fn t() {}\n}\n"),
            [14, 1, 22]
        );
        assert_eq!(
            test_lines("fn p() {}\n#[cfg(test)]\n#[allow(\n    dead_code,\n)]\nfn helper() {}\n"),
            [20, 1, 15]
        );
        assert_eq!(
            test_lines("#[cfg(test)]\n#[doc = \"a [ b\"]\nmod t {\n    fn t() {}\n}\n"),
            [14, 1, 20]
        );
        assert_eq!(
            test_lines(
                "#[cfg(test)]\n#[expect(\n    dead_code,\n    reason = \"x ] y\"\n)]\nmod t {\n    fn t() {}\n}\n"
            ),
            [14, 1, 23]
        );
        assert_eq!(
            test_lines("#[cfg(all(\n    test,\n    not(loom)\n))]\nmod t {\n    fn t() {}\n}\n"),
            [14, 1, 22]
        );
        // An attribute before the cfg is outside the module; a comment between is inside.
        assert_eq!(
            test_lines("#[allow(dead_code)]\n#[cfg(test)]\n// why\nmod t {\n    fn t() {}\n}\n"),
            [15, 1, 19]
        );
    }

    #[test]
    fn a_nested_test_module_is_test_code() {
        let nested =
            "mod outer {\n    #[cfg(test)]\n    mod tests {\n        fn t() {}\n    }\n}\n";
        assert_eq!(
            Tree::new("nested", &[("nested.rs", nested)]).totals(),
            [16, 1, 19]
        );
    }

    #[test]
    fn listed_files_must_be_tracked() {
        let tree = Tree::new("listed", &[]);
        let err = tree
            .count_with(&["crates/a/src/listed_tests.rs", "crates/a/src/gone_tests.rs"])
            .unwrap_err();
        assert_eq!(
            err,
            "listed test file is not tracked by git: crates/a/src/gone_tests.rs"
        );
        let err = count_tree(
            &tree.root,
            &tree.tracked,
            &["crates/a/src/listed_tests.rs"],
            &["crates/a/src/gone.rs"],
        )
        .unwrap_err();
        assert_eq!(
            err,
            "listed support file is not tracked by git: crates/a/src/gone.rs"
        );
    }

    #[test]
    fn an_unlisted_test_file_is_an_error() {
        for name in [
            "more_tests.rs",
            "tests.rs",
            "x_loom.rs",
            "loom_model/m.rs",
            "x/tests/mod.rs",
            "tests/helper.rs",
        ] {
            let tree = Tree::new("unlisted", &[(name, "fn x() {}\n")]);
            let err = tree
                .count_with(&["crates/a/src/listed_tests.rs"])
                .unwrap_err();
            assert_eq!(
                err,
                format!("test file not in test_files: crates/a/src/{name}")
            );
        }
        for name in ["listed_tests/child.rs", "listed_tests/deep/grandchild.rs"] {
            let tree = Tree::new("child", &[(name, "fn c() {}\n")]);
            let err = tree
                .count_with(&["crates/a/src/listed_tests.rs"])
                .unwrap_err();
            assert_eq!(
                err,
                format!(
                    "file under the module directory of a test file, not in test_files: crates/a/src/{name}"
                )
            );
            let listed = format!("crates/a/src/{name}");
            let table = tree
                .count_with(&["crates/a/src/listed_tests.rs", &listed])
                .unwrap();
            assert!(
                table.ends_with("total                  14          1         16\n"),
                "{table}"
            );
        }
    }

    #[test]
    fn a_missing_or_unreadable_file_is_an_error() {
        let tree = Tree::new("missing", &[]);
        std::fs::remove_file(tree.root.join("crates/a/src/support.rs")).unwrap();
        let err = tree
            .count_with(&["crates/a/src/listed_tests.rs"])
            .unwrap_err();
        assert_eq!(
            err,
            "tracked file missing from the working tree: crates/a/src/support.rs"
        );
        let tree = Tree::new("tokens", &[("broken.rs", "fn f() { \"unterminated\n")]);
        let err = tree
            .count_with(&["crates/a/src/listed_tests.rs"])
            .unwrap_err();
        assert!(
            err.starts_with("crates/a/src/broken.rs: not Rust tokens"),
            "{err}"
        );
    }
}
