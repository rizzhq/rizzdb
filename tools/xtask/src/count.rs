//! `cargo xtask count-lines`: the Rust lines under `crates/` that are neither blank nor
//! comment-only (a line whose first non-blank characters are `//`), per crate and in total, in
//! three classes (Phase 29a spec, "Line count"; the classification was fixed at that phase's
//! first commit):
//!
//! - test: every file under a crate's `tests/` directory; the test files under `crates/*/src`
//!   ([`is_test_named`]: named `*tests.rs` or `*_loom.rs`, under a `tests/` or `loom_*/`
//!   directory, or under the module directory of another test file), which are reachable only
//!   through a `mod` under `cfg(test)`, `cfg(loom)` or `cfg(shuttle)`; and inline test
//!   modules: a `mod name { ... }` at any depth with a `#[cfg(...)]` whose predicate names
//!   `test` or `loom` outside `not(...)` (so not `feature = "testing"`, not `not(test)`),
//!   counted from that attribute's line to the closing brace.
//! - support: the files in [`SUPPORT_FILES`], which Phase 29a gates behind the `testing`
//!   feature. A file split out later from a counted file, holding only `testing`-gated code,
//!   is listed in its commit.
//! - production: everything else.
//!
//! Only files tracked by git and present in the working tree (excluding working-tree deletions)
//! are counted. Errors (nothing is printed): a listed support file that git does not track; a
//! tracked file passed to `count_tree` that is missing from the working tree; a file that is not
//! Rust tokens.

use crate::tokens::{Tok, attr_args, direct, items, lex, named, names_outside_not};
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;
use std::process::Command;

/// Whether `file` (`crates/<crate>/src/...`) is named as a test file: `*tests.rs`,
/// `*_loom.rs`, or `*_kani.rs`, or under a `tests/` or `loom_*/` directory.
fn is_test_named(file: &str) -> bool {
    let parts: Vec<&str> = file.split('/').collect();
    if parts.len() < 4 || parts[2] != "src" {
        return false;
    }
    let (dirs, base) = (&parts[3..parts.len() - 1], parts[parts.len() - 1]);
    base.ends_with("tests.rs")
        || base.ends_with("_loom.rs")
        || base.ends_with("_kani.rs")
        || dirs.iter().any(|d| d.starts_with("loom_") || *d == "tests")
}

/// The test files under `crates/*/src` among `tracked`: the test-named ones and every file under
/// the module directory of a test file.
pub(crate) fn test_files(tracked: &[String]) -> Vec<&str> {
    let mut found: Vec<&str> = tracked
        .iter()
        .map(String::as_str)
        .filter(|f| is_test_named(f))
        .collect();
    loop {
        let dirs: Vec<String> = found
            .iter()
            .map(|f| {
                let stem = f
                    .strip_suffix("/mod.rs")
                    .or_else(|| f.strip_suffix(".rs"))
                    .unwrap_or(f);
                format!("{stem}/")
            })
            .collect();
        let more: Vec<&str> = tracked
            .iter()
            .map(String::as_str)
            .filter(|f| !found.contains(f) && dirs.iter().any(|d| f.starts_with(d.as_str())))
            .collect();
        if more.is_empty() {
            return found;
        }
        found.extend(more);
    }
}

/// Files whose code is behind the `testing` feature.
pub(crate) const SUPPORT_FILES: &[&str] = &[
    "crates/rizzdb-log/src/state.rs",
    "crates/rizzdb-log/src/testing.rs",
    "crates/rizzdb-log/src/testing/full_state.rs",
    "crates/rizzdb-lsm/src/colscan/merge_all.rs",
    "crates/rizzdb-store/src/reference.rs",
    "crates/rizzdb-txn/src/ordered/probe.rs",
    "crates/rizzdb/src/testing.rs",
    "crates/rizzdb-txn/src/testing.rs",
    "crates/rizzdb-txn/src/testing/fuzz.rs",
];

/// The line ranges (1-based, inclusive) of the inline test modules in `range`.
pub(crate) fn test_modules(toks: &[Tok], range: Range<usize>, out: &mut Vec<(usize, usize)>) {
    for item in items(toks, range) {
        let cfg = item.attrs.iter().find(|attr| {
            attr_args(toks, attr, "cfg").is_some_and(|args| {
                names_outside_not(toks, args.clone(), "test")
                    || names_outside_not(toks, args.clone(), "loom")
                    || names_outside_not(toks, args.clone(), "shuttle")
                    || names_outside_not(toks, args, "kani")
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
fn count_tree(root: &Path, tracked: &[String], support_files: &[&str]) -> Result<String, String> {
    let mut errors = Vec::new();
    let is_tracked = |file: &str| tracked.iter().any(|t| t == file);
    let test_files = test_files(tracked);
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

/// Lists git-tracked `.rs` files under `crates/`, excluding files deleted in the working tree
/// (`git ls-files --deleted`) so `cargo xtask count-lines` works before `git rm`.
pub(crate) fn tracked_rust_files(root: &Path) -> Result<Vec<String>, String> {
    let ls_files = |extra: &[&str]| -> Result<Vec<String>, String> {
        let out = Command::new("git")
            .args(["-c", "core.quotePath=false", "ls-files"])
            .args(extra)
            .args(["--", "crates/*.rs"])
            .current_dir(root)
            .output()
            .map_err(|e| format!("cannot run git ls-files: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "git ls-files failed: {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_owned)
            .collect())
    };
    let deleted: std::collections::HashSet<String> =
        ls_files(&["--deleted"])?.into_iter().collect();
    let mut tracked = ls_files(&[])?;
    tracked.retain(|path| !deleted.contains(path));
    Ok(tracked)
}

/// Lists tracked (non-deleted) plus untracked non-ignored `.rs` files under `crates/` so
/// `cargo xtask health` evaluates newly split modules before `git add`.
pub(crate) fn working_tree_rust_files(root: &Path) -> Result<Vec<String>, String> {
    let mut files = tracked_rust_files(root)?;
    let out = Command::new("git")
        .args([
            "-c",
            "core.quotePath=false",
            "ls-files",
            "--others",
            "--exclude-standard",
            "--",
            "crates/*.rs",
        ])
        .current_dir(root)
        .output()
        .map_err(|e| format!("cannot run git ls-files --others: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git ls-files --others failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let mut seen: std::collections::HashSet<String> = files.iter().cloned().collect();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if seen.insert(line.to_owned()) {
            files.push(line.to_owned());
        }
    }
    files.sort();
    Ok(files)
}

/// The table for the repository at `root`.
pub(crate) fn count_lines(root: &Path) -> Result<String, String> {
    let tracked = tracked_rust_files(root)?;
    count_tree(root, &tracked, SUPPORT_FILES)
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

        fn count(&self) -> Result<String, String> {
            count_tree(&self.root, &self.tracked, &["crates/a/src/support.rs"])
        }

        /// The totals `[production, support, test]`.
        fn totals(&self) -> [usize; 3] {
            let table = self.count().unwrap();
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
        let table = tree.count().unwrap();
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
    fn listed_support_files_must_be_tracked() {
        let tree = Tree::new("listed", &[]);
        let err = count_tree(&tree.root, &tree.tracked, &["crates/a/src/gone.rs"]).unwrap_err();
        assert_eq!(
            err,
            "listed support file is not tracked by git: crates/a/src/gone.rs"
        );
    }

    #[test]
    fn test_named_files_and_their_module_directories_are_test_code() {
        // Each one-line file joins the 15 test lines of the base tree.
        for name in [
            "more_tests.rs",
            "tests.rs",
            "x_loom.rs",
            "loom_model/m.rs",
            "x/tests/mod.rs",
            "tests/helper.rs",
            "listed_tests/child.rs",
            "listed_tests/deep/grandchild.rs",
        ] {
            let tree = Tree::new("named", &[(name, "fn x() {}\n")]);
            assert_eq!(tree.totals(), [14, 1, 16], "{name}");
        }
        // A file beside a test file, not under its module directory, is production code.
        let tree = Tree::new("beside", &[("listed_tests_helper.rs", "fn x() {}\n")]);
        assert_eq!(tree.totals(), [15, 1, 15]);
    }

    #[test]
    fn a_missing_or_unreadable_file_is_an_error() {
        let tree = Tree::new("missing", &[]);
        std::fs::remove_file(tree.root.join("crates/a/src/support.rs")).unwrap();
        let err = tree.count().unwrap_err();
        assert_eq!(
            err,
            "tracked file missing from the working tree: crates/a/src/support.rs"
        );
        let tree = Tree::new("tokens", &[("broken.rs", "fn f() { \"unterminated\n")]);
        let err = tree.count().unwrap_err();
        assert!(
            err.starts_with("crates/a/src/broken.rs: not Rust tokens"),
            "{err}"
        );
    }

    #[test]
    fn working_tree_deleted_files_are_excluded_from_tracked_listing() {
        let tree = Tree::new("deleted", &[("obsolete.rs", "fn dead() {}\n")]);
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&tree.root)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["add", "crates"]);

        // Remove a tracked file from the working tree without `git rm`.
        std::fs::remove_file(tree.root.join("crates/a/src/obsolete.rs")).unwrap();

        let tracked = tracked_rust_files(&tree.root).unwrap();
        assert!(
            !tracked.iter().any(|p| p == "crates/a/src/obsolete.rs"),
            "deleted working-tree file should be skipped: {tracked:?}"
        );
        assert!(
            tracked.iter().any(|p| p == "crates/a/src/lib.rs"),
            "live tracked file should remain: {tracked:?}"
        );
        let table = count_tree(&tree.root, &tracked, &["crates/a/src/support.rs"]).unwrap();
        assert!(table.contains("total"), "{table}");
    }
}
