//! Execution driver for `cargo xtask check-disallowed`.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;

use super::deps_rules::is_workspace_crate;
use super::query_rules::THREAD_LOCAL_CRATES;
use super::trait_rules::{
    DISALLOWED_ALLOW_FILES, FORWARDING_WRAPPERS, check_trait_impls_in_source,
    check_wrapper_forwarding_in_source, disallowed_allow_attrs, forbidden_prod_lint_attrs,
    verify_regulated_traits,
};
use super::{
    CODEC_FNS, FallibleRule, Lint, Res, Rule, Source, WorkspaceSymbols, bare_cargo_bin_exe,
    broken_links, byte_estimator_wildcards, canonical_semantics, crate_srcs, dispatch_uses,
    edge_lines, edge_violates, error_classifier_wildcards, error_string_matching, files, has_word,
    hidden_calls, index_gates, is_production_name, is_rust, limit_uses, living_spec_content_lines,
    lock_reexports, loom_names, markdown_syntax_errors, memory_method_bans, model_uses,
    raw_parts_uses, result_string_errors, scope_rules, slot_reads, std_locks, test_feature_cfgs,
    testing_gates, thread_locals, tree_features, unbounded_dynamic_allocations,
    unbounded_recursion, unbudgeted_blob_reads, unlinked_adr_refs, unlinked_source_refs,
    unmetered_decode_calls, unranked_sync_locks, unsafe_words, unverified_symbol_refs,
    user_doc_leaks, whole_reads,
};

impl<'a> Lint<'a> {
    pub(super) fn new(root: &'a Path) -> Self {
        Self {
            root,
            rust_cache: RefCell::new(HashMap::new()),
        }
    }

    fn rust(&self, path: &Path) -> Res<Rc<Source>> {
        if let Some(src) = self.rust_cache.borrow().get(path) {
            return Ok(Rc::clone(src));
        }
        let src = Rc::new(Source::rust(self.root, path)?);
        self.rust_cache
            .borrow_mut()
            .insert(path.to_path_buf(), Rc::clone(&src));
        Ok(src)
    }

    /// Runs `rule` on the fixtures and requires exactly their `// VIOLATION:` lines. Returns
    /// `hits/expected` for the summary line.
    pub(super) fn fixture(&self, name: &str, fixtures: &[&str], rule: Rule<'_>) -> Res<String> {
        self.fixture_fallible(name, fixtures, &|src| Ok(rule(src)))
    }

    /// Runs fail-closed `rule` on fixtures and requires exactly their `// VIOLATION:` lines.
    pub(super) fn fixture_fallible(
        &self,
        name: &str,
        fixtures: &[&str],
        rule: FallibleRule<'_>,
    ) -> Res<String> {
        let (mut expected, mut hits, mut wrong) = (0, 0, Vec::new());
        for fixture in fixtures {
            let path = self.root.join("tests/fixtures").join(fixture);
            let src = if is_rust(&path) {
                Source::rust(self.root, &path)
            } else {
                Source::text(self.root, &path)
            }
            .map_err(|e| format!("the {name} fixture: {e}"))?;
            let want: BTreeSet<usize> = (1..=src.lines.len())
                .filter(|&l| src.lines[l - 1].contains("// VIOLATION:"))
                .collect();
            if want.is_empty() {
                return Err(format!(
                    "the {name} fixture {} has no '// VIOLATION:' line",
                    src.rel
                ));
            }
            let got = rule(&src)?;
            expected += want.len();
            hits += got.intersection(&want).count();
            wrong.extend(got.symmetric_difference(&want).map(|&l| src.report(l)));
        }
        if !wrong.is_empty() {
            return Err(format!(
                "the {name} check does not report exactly the fixture's '// VIOLATION:' lines; wrong or missing:\n{}",
                wrong.join("\n")
            ));
        }
        Ok(format!("{hits}/{expected}"))
    }

    /// Runs a token rule over `paths`; an error lists the reported lines under `message`.
    fn scan(&self, paths: &[PathBuf], message: &str, rule: Rule<'_>) -> Res<()> {
        self.scan_fallible(paths, message, &|src| Ok(rule(src)))
    }

    /// Runs a fail-closed `syn`-based rule over `paths`.
    fn scan_fallible(&self, paths: &[PathBuf], message: &str, rule: FallibleRule<'_>) -> Res<()> {
        let mut report = Vec::new();
        for path in paths {
            let src = self.rust(path)?;
            report.extend(rule(&src)?.into_iter().map(|l| src.report(l)));
        }
        if report.is_empty() {
            Ok(())
        } else {
            Err(format!("{message}:\n{}", report.join("\n")))
        }
    }

    fn non_empty(&self, name: &str, paths: Vec<PathBuf>) -> Res<Vec<PathBuf>> {
        if paths.is_empty() {
            return Err(format!("no source files found for the {name} check"));
        }
        Ok(paths)
    }

    fn cargo(&self, dir: &Path, args: &[&str]) -> Res<(bool, String)> {
        let out = Command::new("cargo")
            .args(args)
            .current_dir(dir)
            .output()
            .map_err(|e| format!("cannot run cargo {}: {e}", args.join(" ")))?;
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        Ok((out.status.success(), text))
    }

    /// ADR-0011: clippy flags every disallowed method and type of `clippy.toml` on the fixture
    /// crate, which uses each path once: the configuration is active and names no path that
    /// does not exist.
    pub(super) fn clippy_config(&self) -> Res<()> {
        let toml = std::fs::read_to_string(self.root.join("clippy.toml"))
            .map_err(|e| format!("cannot read clippy.toml: {e}"))?;
        let expected = toml.lines().filter(|l| l.contains("path = ")).count();
        if expected == 0 {
            return Err("clippy.toml lists no disallowed path".into());
        }
        let stamp_path = self.root.join("target/xtask-clippy-fixture.stamp");
        let no_cache = std::env::var_os("XTASK_NO_CACHE").is_some_and(|v| !v.is_empty());
        if !no_cache {
            let stamp = self.clippy_fixture_stamp(&toml)?;
            if std::fs::read_to_string(&stamp_path).ok().as_deref() == Some(stamp.as_str()) {
                println!(
                    "check-disallowed: ok ({expected}/{expected} methods and types flagged, cached)"
                );
                return Ok(());
            }
        }
        let (ok, output) = self.cargo(
            &self.root.join("tests/fixtures/disallowed"),
            &["clippy", "--quiet", "--", "-D", "warnings"],
        )?;
        let missing: Vec<&str> = output
            .lines()
            .filter(|l| {
                l.contains("does not refer to a reachable")
                    || l.contains("does not refer to an existing")
            })
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "clippy.toml lists a path that does not exist:\n{}",
                missing.join("\n")
            ));
        }
        let flagged = output
            .lines()
            .filter(|l| {
                l.contains("use of a disallowed method") || l.contains("use of a disallowed type")
            })
            .count();
        if ok || flagged != expected {
            return Err(format!(
                "expected {expected} disallowed-method/type errors, got {flagged} (clippy passed: {ok})\n{output}"
            ));
        }
        if let Some(parent) = stamp_path.parent() {
            let stamp = self.clippy_fixture_stamp(&toml)?;
            let _ = std::fs::create_dir_all(parent);
            let _ = std::fs::write(&stamp_path, &stamp);
        }
        println!("check-disallowed: ok ({flagged}/{expected} methods and types flagged)");
        Ok(())
    }

    /// Deterministic FNV-1a fingerprint over every file that can change the `clippy.toml` fixture
    /// check's outcome. `tests/fixtures/disallowed/Cargo.lock` is untracked and absent on fresh
    /// checkouts until clippy runs, so it is hashed when present.
    fn clippy_fixture_stamp(&self, clippy_toml: &str) -> Res<String> {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |bytes: &[u8]| {
            for &b in bytes {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
            h ^= 0xff;
            h = h.wrapping_mul(0x0100_0000_01b3);
        };
        mix(clippy_toml.as_bytes());
        for rel in [
            "rust-toolchain.toml",
            "tests/fixtures/disallowed/Cargo.toml",
            "tests/fixtures/disallowed/src/main.rs",
        ] {
            let data = std::fs::read(self.root.join(rel))
                .map_err(|e| format!("cannot read {rel}: {e}"))?;
            mix(&data);
        }
        match std::fs::read(self.root.join("tests/fixtures/disallowed/Cargo.lock")) {
            Ok(data) => mix(&data),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => mix(b"<missing>"),
            Err(e) => {
                return Err(format!(
                    "cannot read tests/fixtures/disallowed/Cargo.lock: {e}"
                ));
            }
        }
        Ok(format!("{h:016x}\n"))
    }

    pub(super) fn slot(&self) -> Res<()> {
        let fixture = self.fixture("slot", &["slot/reads.rs"], &slot_reads)?;
        let mut dirs = Vec::new();
        for name in [
            "rizzdb-txn",
            "rizzdb-seg",
            "rizzdb-store",
            "rizzdb-exec",
            "rizzdb-query",
            "rizzdb-lsm",
            "rizzdb-index",
            "rizzdb-server",
            "rizzdb",
        ] {
            let dir = self.root.join("crates").join(name).join("src");
            if !dir.is_dir() {
                return Err(format!(
                    "the slot check's directory crates/{name}/src does not exist (moved? update its scope)"
                ));
            }
            dirs.push(dir);
        }
        let paths = self.non_empty("slot", files(&dirs, &is_production_name)?)?;
        self.scan(
            &paths,
            "positional slot reads without Row::slot or a '// slot:' marker",
            &slot_reads,
        )?;
        println!(
            "check-disallowed: slot reads ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    pub(super) fn dispatch(&self) -> Res<()> {
        let fixture = self.fixture("dispatch", &["dispatch/types.rs"], &|s| {
            dispatch_uses(s, &CODEC_FNS)
        })?;
        let codec_dir = self.root.join("crates/rizzdb-log/src/codec");
        let types_dir = self.root.join("crates/rizzdb-core/src/types");
        let skip = [
            self.root.join("crates/rizzdb-core/src/value.rs"),
            self.root.join("crates/rizzdb-core/src/array_val.rs"),
            // Test-support fuzz harnesses that intentionally match every DataType exhaustively
            // (enforced by `health::oracle_cov`).
            self.root.join("crates/rizzdb/src/testing.rs"),
            self.root.join("crates/rizzdb-txn/src/testing/fuzz.rs"),
        ];
        let bench = self.root.join("crates/rizzdb-bench");
        let all_srcs = crate_srcs(self.root)?;
        let paths = self.non_empty(
            "dispatch",
            files(&all_srcs, &|p| {
                is_production_name(p)
                    && !p.starts_with(&bench)
                    && !p.starts_with(&types_dir)
                    && !p.starts_with(&codec_dir)
                    && !skip.iter().any(|s| s == p)
            })?,
        )?;
        let codec_paths = self.non_empty(
            "dispatch(codec)",
            files(&all_srcs, &|p| {
                is_production_name(p) && p.starts_with(&codec_dir)
            })?,
        )?;
        let message = "Decimal, Date or Timestamp variants named outside the dispatch point (docs/internals/sql-and-types.md)";
        self.scan(&paths, message, &|s| dispatch_uses(s, &[]))?;
        self.scan(&codec_paths, message, &|s| dispatch_uses(s, &CODEC_FNS))?;
        println!(
            "check-disallowed: type dispatch ok ({} files; fixture: {fixture} flagged)",
            paths.len() + codec_paths.len()
        );
        Ok(())
    }

    /// ADR-0113 / ADR-0123 / docs/internals/crates-and-errors.md: the only `unsafe` code is confined to the audited
    /// allocator module (`crates/rizzdb-core/src/memory/alloc.rs`) and Linux `io_uring` backend
    /// (`crates/rizzdb-log/src/vfs/io_uring.rs`); the workspace lint is `deny`, so this keeps
    /// any other file from allowing it.
    pub(super) fn unsafe_code(&self) -> Res<()> {
        let allowed = [
            "crates/rizzdb-core/src/memory/alloc.rs",
            "crates/rizzdb-log/src/vfs/io_uring.rs",
        ];
        let mut allowed_paths = Vec::with_capacity(allowed.len());
        for rel in allowed {
            let abs = self.root.join(rel);
            let text =
                std::fs::read_to_string(&abs).map_err(|e| format!("cannot read {rel}: {e}"))?;
            if !text.contains("allow(unsafe_code)") {
                return Err(format!(
                    "{rel} no longer allows unsafe code; update this check and docs/internals/crates-and-errors.md"
                ));
            }
            allowed_paths.push(abs);
        }
        let paths = files(&[self.root.join("crates"), self.root.join("tests")], &|p| {
            is_rust(p) && !allowed_paths.iter().any(|a| a == p)
        })?;
        let mut report = Vec::new();
        for path in &paths {
            let src = Source::rust(self.root, path)?;
            report.extend(unsafe_words(&src).into_iter().map(|l| src.report(l)));
        }
        if !report.is_empty() {
            return Err(format!(
                "unsafe code outside audited modules (ADR-0113, ADR-0123, docs/internals/crates-and-errors.md):\n{}",
                report.join("\n")
            ));
        }
        println!(
            "check-disallowed: unsafe confined to {} audited modules ok ({} files)",
            allowed.len(),
            paths.len()
        );
        Ok(())
    }

    pub(super) fn loom(&self) -> Res<()> {
        let fixture = self.fixture(
            "loom-name",
            &["loom/names.rs", "loom/gated_loom.rs"],
            &loom_names,
        )?;
        let paths = self.non_empty("loom-name", files(&crate_srcs(self.root)?, &is_rust)?)?;
        self.scan(
            &paths,
            "fn or mod names that the loom filter 'loom_' would select outside cfg(loom) code",
            &loom_names,
        )?;
        println!(
            "check-disallowed: loom names ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    pub(super) fn raw_parts(&self) -> Res<()> {
        let fixture = self.fixture("raw-parts", &["raw_parts/uses.rs"], &raw_parts_uses)?;
        let mut dirs = crate_srcs(self.root)?;
        dirs.push(self.root.join("tests/model/src"));
        dirs.push(self.root.join("tests/seed/src"));
        let skip = [
            self.root.join("crates/rizzdb-core/src/batch.rs"),
            self.root.join("crates/rizzdb-lsm/src/decode_sink.rs"),
            self.root.join("crates/rizzdb-lsm/src/encoding/decode.rs"),
            self.root.join("crates/rizzdb-lsm/src/encoding/select.rs"),
        ];
        let paths = self.non_empty(
            "raw-parts",
            files(&dirs, &|p| {
                is_production_name(p) && !skip.iter().any(|s| s == p)
            })?,
        )?;
        self.scan(
            &paths,
            "Column::raw_parts_mut outside batch.rs and the column decoders (decode_sink.rs, encoding/{decode,select}.rs)",
            &raw_parts_uses,
        )?;
        println!(
            "check-disallowed: raw parts confined ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    /// No build without dev-dependencies has test machinery.
    pub(super) fn testing_feature(&self) -> Res<()> {
        let tree_fixture = self.fixture("tree-feature", &["testing/tree.txt"], &tree_features)?;
        let args = [
            "tree",
            "--quiet",
            "-e",
            "features,no-dev",
            "--workspace",
            "--target",
            "all",
        ];
        let (ok, tree) = self.cargo(self.root, &args)?;
        if !ok || !tree.lines().any(|l| l.starts_with("rizzdb-txn v")) {
            return Err(format!("cargo {} failed:\n{tree}", args.join(" ")));
        }
        let src = Source::from_text("cargo tree", &tree);
        let found: Vec<String> = tree_features(&src)
            .into_iter()
            .map(|l| src.lines[l - 1].clone())
            .collect();
        if !found.is_empty() {
            return Err(format!(
                "a build without dev-dependencies enables a testing or verify feature:\n{}",
                found.join("\n")
            ));
        }
        let unified = self.test_features_alone()?;
        let gate_fixture = self.fixture("testing-gate", &["testing/gates.rs"], &testing_gates)?;
        let paths = self.non_empty("testing-gate", files(&crate_srcs(self.root)?, &is_rust)?)?;
        self.scan(
            &paths,
            "'mod testing' or 'struct TestHooks' without the attribute '#[cfg(feature = \"testing\")]'",
            &testing_gates,
        )?;
        let cfg_fixture = self.fixture("testing-cfg", &["testing/cfgs.rs"], &test_feature_cfgs)?;
        self.scan(
            &paths,
            "a cfg naming both test and feature = \"testing\" (use the feature only)",
            &test_feature_cfgs,
        )?;
        println!(
            "check-disallowed: testing feature ok (cargo tree no-dev, all targets: none; each of {unified} crates' tests alone enable their test features; fixture: {tree_fixture} flagged; testing gates: {} files, fixture: {gate_fixture} flagged; test-and-feature cfgs: fixture: {cfg_fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    /// Each workspace crate's tests, built alone (`cargo nextest run -p <crate>`), enable the test
    /// feature of every workspace crate they build (`testing`, else `type-oracle`): a per-crate
    /// reproduce runs the same oracles and hooks as a `--workspace` run, where features unify.
    /// Returns how many crates were checked.
    fn test_features_alone(&self) -> Res<usize> {
        let (ok, meta) = self.cargo(
            self.root,
            &["metadata", "--quiet", "--format-version", "1", "--no-deps"],
        )?;
        let meta: serde_json::Value = serde_json::from_str(meta.trim())
            .map_err(|e| format!("cargo metadata is not JSON (ok: {ok}): {e}"))?;
        let packages = meta["packages"]
            .as_array()
            .ok_or("cargo metadata lists no packages")?;
        let mut wanted = std::collections::BTreeMap::new();
        let mut names = Vec::new();
        for package in packages {
            let name = package["name"].as_str().ok_or("a package without a name")?;
            names.push(name.to_owned());
            let features = &package["features"];
            if let Some(feature) = ["testing", "type-oracle"]
                .into_iter()
                .find(|f| features.get(*f).is_some())
            {
                wanted.insert(name.to_owned(), feature);
            }
        }
        if !wanted.contains_key("rizzdb-txn") {
            return Err("cargo metadata: rizzdb-txn has no testing feature".into());
        }
        let mut missing = Vec::new();
        for name in &names {
            let args = [
                "tree",
                "--quiet",
                "-p",
                name,
                "-e",
                "normal,dev",
                "--target",
                "all",
                "-f",
                "{p} [{f}]",
                "--prefix",
                "none",
            ];
            let (ok, tree) = self.cargo(self.root, &args)?;
            if !ok {
                return Err(format!("cargo {} failed:\n{tree}", args.join(" ")));
            }
            let mut seen = std::collections::BTreeSet::new();
            for line in tree.lines() {
                let Some((dep, rest)) = line.split_once(' ') else {
                    continue;
                };
                let Some(feature) = wanted.get(dep) else {
                    continue;
                };
                if dep == name || !seen.insert(dep) {
                    continue;
                }
                let features = rest
                    .rsplit_once('[')
                    .map_or("", |(_, f)| f.trim_end_matches(']'));
                if !features.split(',').any(|f| f == *feature) {
                    missing.push(format!("{name}: {dep}/{feature}"));
                }
            }
        }
        if !missing.is_empty() {
            return Err(format!(
                "a crate's tests built alone do not enable a dependency's test feature (enable it \
                 in the crate's dev-dependencies or its own `testing` feature):\n{}",
                missing.join("\n")
            ));
        }
        Ok(names.len())
    }

    pub(super) fn index_gates(&self) -> Res<()> {
        let fixture = self.fixture("index-gate", &["index_gates/gates.rs"], &index_gates)?;
        let src = self.root.join("crates/rizzdb-index/src");
        // `src/testing.rs` and the files below `src/testing/` are a module gated in `lib.rs`.
        let paths = self.non_empty(
            "index-gate",
            files(std::slice::from_ref(&src), &|p| {
                is_rust(p) && p != src.join("testing.rs") && !p.starts_with(src.join("testing"))
            })?,
        )?;
        self.scan(
            &paths,
            "a test-support item of rizzdb-index without a 'feature = \"testing\"' gate",
            &index_gates,
        )?;
        println!(
            "check-disallowed: index test gates ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    pub(super) fn model(&self) -> Res<()> {
        let fixture = self.fixture("model-use", &["model/uses.rs"], &model_uses)?;
        let bench = self.root.join("crates/rizzdb-bench/src");
        let paths = self.non_empty(
            "model-use",
            files(&crate_srcs(self.root)?, &|p| {
                is_rust(p) && !p.starts_with(&bench)
            })?,
        )?;
        self.scan(
            &paths,
            "rizzdb_model named under crates/*/src outside rizzdb-bench (unit tests use rizzdb_seed)",
            &model_uses,
        )?;
        println!(
            "check-disallowed: model uses ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    /// Phase 29c (ADR-0041 decisions 2, 7 and 8): the invariants crate privacy enforced while
    /// the foundation and the index code were modules of `rizzdb-txn`.
    pub(super) fn foundation(&self) -> Res<()> {
        let edge_fixture = self.fixture("dependency-edge", &["deps/edges.txt"], &edge_lines)?;
        let (ok, metadata) = self.cargo(
            self.root,
            &["metadata", "--quiet", "--format-version", "1", "--no-deps"],
        )?;
        let json: serde_json::Value = serde_json::from_str(&metadata)
            .map_err(|e| format!("cargo metadata (passed: {ok}) did not print JSON: {e}"))?;
        let packages = json["packages"]
            .as_array()
            .ok_or("cargo metadata lists no packages")?;
        let (mut edges, mut members) = (Vec::new(), BTreeSet::new());
        let mut unknown = Vec::new();
        for pkg in packages {
            let from = pkg["name"]
                .as_str()
                .ok_or("cargo metadata: a package without a name")?;
            if !is_workspace_crate(from) {
                unknown.push(from.to_owned());
            }
            members.insert(PathBuf::from(pkg["manifest_path"].as_str().unwrap_or("")));
            for dep in pkg["dependencies"]
                .as_array()
                .map_or(&[][..], Vec::as_slice)
            {
                let to = dep["name"]
                    .as_str()
                    .ok_or("cargo metadata: a dependency without a name")?;
                edges.push((
                    from.to_owned(),
                    to.to_owned(),
                    dep["kind"].as_str().unwrap_or("normal").to_owned(),
                ));
            }
        }
        if !unknown.is_empty() {
            return Err(format!(
                "workspace crate(s) not listed in WORKSPACE_DAG (add to tools/xtask/src/lint.rs and amend ADR-0041):\n{}",
                unknown.join("\n")
            ));
        }
        if !edges
            .iter()
            .any(|(f, t, k)| f == "rizzdb-txn" && t == "rizzdb-sync" && k == "normal")
        {
            return Err("cargo metadata lists no edge rizzdb-txn -> rizzdb-sync".into());
        }
        let bad: Vec<String> = edges
            .iter()
            .filter(|(f, t, k)| edge_violates(f, t, k))
            .map(|(f, t, k)| format!("{f} -> {t} ({k})"))
            .collect();
        if !bad.is_empty() {
            return Err(format!(
                "dependency edges against the workspace crate DAG (ADR-0041; update WORKSPACE_DAG and amend ADR-0041 for intentional layer changes):\n{}",
                bad.join("\n")
            ));
        }
        // No manifest outside the workspace's members names the two crates, so no crate escapes
        // the edge rule by not being a member.
        let manifests = files(&[self.root.to_path_buf()], &|p| {
            p.file_name().is_some_and(|n| n == "Cargo.toml")
        })?;
        let mut outside = Vec::new();
        for manifest in &manifests {
            if *manifest == self.root.join("Cargo.toml") || members.contains(manifest) {
                continue;
            }
            let src = Source::text(self.root, manifest)?;
            if src
                .lines
                .iter()
                .any(|l| has_word(l, "rizzdb-sync", "-") || has_word(l, "rizzdb-index", "-"))
            {
                outside.push(src.rel);
            }
        }
        if !outside.is_empty() {
            return Err(format!(
                "a manifest outside the workspace's members names rizzdb-sync or rizzdb-index:\n{}",
                outside.join("\n")
            ));
        }

        let hidden_fixture =
            self.fixture("hidden-call", &["deps/hidden_calls.rs"], &hidden_calls)?;
        let mut dirs = Vec::new();
        for name in ["rizzdb-query", "rizzdb-bench"] {
            let dir = self.root.join("crates").join(name);
            if !dir.is_dir() {
                return Err(format!(
                    "the hidden-call check's directory crates/{name} does not exist"
                ));
            }
            dirs.push(dir);
        }
        let hidden = self.non_empty("hidden-call", files(&dirs, &is_rust)?)?;
        self.scan(
            &hidden,
            "rizzdb-query or rizzdb-bench names a re-exported foundation type or calls a #[doc(hidden)] method (ADR-0041 decision 7)",
            &hidden_calls,
        )?;

        let txn = files(&[self.root.join("crates/rizzdb-txn/src")], &is_rust)?;
        let (mut report, mut locks_seen) = (Vec::new(), false);
        for path in &txn {
            let src = self.rust(path)?;
            let (found, seen) = lock_reexports(&src);
            report.extend(
                found
                    .into_iter()
                    .map(|(l, stmt)| format!("{}:{l}: {stmt}", src.rel)),
            );
            locks_seen |= seen && src.rel.ends_with("/src/locks.rs");
        }
        if !locks_seen {
            report.push(
                "crates/rizzdb-txn/src/locks.rs: the re-export of the six lock items is missing"
                    .into(),
            );
        }
        if !report.is_empty() {
            return Err(format!(
                "rizzdb_txn::locks must re-export exactly BUCKETS, LockClass, LockStats, LockStatsSnapshot, WORK_BOUND and rank, and nothing else of rizzdb-txn but the root's WaitHistogram (ADR-0041 decision 8):\n{}",
                report.join("\n")
            ));
        }
        println!(
            "check-disallowed: dependency direction ok ({} edges; fixture: {edge_fixture} flagged; {} manifests); hidden calls ok ({} files; fixture: {hidden_fixture} flagged); lock re-exports ok ({} files)",
            edges.len(),
            manifests.len(),
            hidden.len(),
            txn.len()
        );
        Ok(())
    }
}

impl Lint<'_> {
    /// Validates `docs/adr/NNNN-*.md` Markdown metadata headers (`# ADR-NNNN — <title>` followed
    /// by `- **Status:**`, `- **Created:**`, and optional clickable lineage fields; no YAML front
    /// matter and no `Issues:`/`Tasks:` leak).
    /// References name existing ADRs (`docs/adr/`), code/scripts/living docs never cite
    /// `superseded` ADRs, and neither code nor docs cite internal planning/history identifiers
    /// ([`crate::refs`]).
    pub(super) fn references(&self) -> Res<()> {
        super::adr_rules::check_adr_directory(self.root)?;
        let known = crate::refs::Known::read(self.root)?;
        let dangling_or_superseded = |src: &Source| -> BTreeSet<usize> {
            (1..=src.lines.len())
                .filter(|&l| {
                    crate::refs::refs(&src.lines[l - 1])
                        .iter()
                        .any(|r| !known.exists_active(r))
                        || (l > 1
                            && crate::refs::cross_line_refs(&src.lines[l - 2], &src.lines[l - 1])
                                .iter()
                                .any(|r| !known.exists_active(r)))
                })
                .collect()
        };
        let dangling_any_status = |src: &Source| -> BTreeSet<usize> {
            (1..=src.lines.len())
                .filter(|&l| {
                    crate::refs::refs(&src.lines[l - 1])
                        .iter()
                        .any(|r| !known.exists(r))
                        || (l > 1
                            && crate::refs::cross_line_refs(&src.lines[l - 2], &src.lines[l - 1])
                                .iter()
                                .any(|r| !known.exists(r)))
                })
                .collect()
        };
        let fixture = self.fixture(
            "reference",
            &["references/references.txt"],
            &dangling_or_superseded,
        )?;
        let fixtures = self.root.join("tests/fixtures");
        let mut code_dirs = vec![self.root.join("crates"), self.root.join("tests")];
        let demo_dir = self.root.join("demo");
        if demo_dir.is_dir() {
            code_dirs.push(demo_dir);
        }
        let code = files(&code_dirs, &|p| is_rust(p) && !p.starts_with(&fixtures))?;
        let mut docs = files(&[self.root.join("docs")], &|p| {
            p.extension().is_some_and(|e| e == "md")
        })?;
        for top in [
            "README.md",
            "CONTRIBUTING.md",
            "SECURITY.md",
            "CHANGELOG.md",
        ] {
            let p = self.root.join(top);
            if p.is_file() {
                docs.push(p);
            }
        }
        let adr_dir = self.root.join("docs/adr");
        let (mut report, mut history) = (Vec::new(), Vec::new());
        for path in code.iter().chain(&docs) {
            let src = Source::text(self.root, path)?;
            let bad = if path.starts_with(&adr_dir) {
                dangling_any_status(&src)
            } else {
                dangling_or_superseded(&src)
            };
            report.extend(bad.into_iter().map(|l| src.report(l)));
            history.extend(
                (1..=src.lines.len())
                    .filter(|&l| {
                        crate::refs::history_refs(&src.lines[l - 1]) > 0
                            || (l > 1
                                && crate::refs::cross_line_history_refs(
                                    &src.lines[l - 2],
                                    &src.lines[l - 1],
                                ) > 0)
                    })
                    .map(|l| src.report(l)),
            );
        }
        let scripts_dir = self.root.join("scripts");
        let script_tests_dir = scripts_dir.join("tests");
        let script_files = if scripts_dir.is_dir() {
            files(&[scripts_dir], &|p| {
                p.extension().is_some_and(|e| e == "py") && !p.starts_with(&script_tests_dir)
            })?
        } else {
            Vec::new()
        };
        for path in &script_files {
            let src = Source::text(self.root, path)?;
            for l in 1..=src.lines.len() {
                let bad_adr = crate::refs::refs(&src.lines[l - 1])
                    .into_iter()
                    .chain(if l > 1 {
                        crate::refs::cross_line_refs(&src.lines[l - 2], &src.lines[l - 1])
                    } else {
                        Vec::new()
                    })
                    .any(|r| {
                        matches!(r, crate::refs::Ref::Adr(_) | crate::refs::Ref::OldAdr(_))
                            && !known.exists_active(&r)
                    });
                if bad_adr {
                    report.push(src.report(l));
                }
            }
        }
        if !report.is_empty() {
            return Err(format!(
                "a reference to a missing or superseded ADR, old form (`ADR NNNN`, `ISS-XXXX`, `#N`), or internal planning ID ({}):\n{}",
                known.summary(),
                report.join("\n")
            ));
        }
        if !history.is_empty() {
            return Err(format!(
                "internal planning/history ID (`MS-NNNN`, `IS-XXXX`, `ISS-XXXX`, `Phase N`, `#N`) found in code or docs (cite `ADR-NNNN` or the rule instead):\n{}",
                history.join("\n")
            ));
        }
        println!(
            "check-disallowed: references ok ({} files, {}; fixture: {fixture} flagged)",
            code.len() + docs.len() + script_files.len(),
            known.summary()
        );
        Ok(())
    }

    /// Enforces zero internal leakage (record IDs, internal workspace crates, engine-internal
    /// jargon) in user-facing docs (`README.md`, `CONTRIBUTING.md`, `SECURITY.md`, `CHANGELOG.md`,
    /// `docs/user/**/*.md`), and checks local relative markdown links across all docs.
    pub(super) fn user_docs(&self) -> Res<()> {
        let fixture = self.fixture("user-docs", &["docs/user_docs.md"], &user_doc_leaks)?;
        let mut user_paths = Vec::new();
        for top in [
            "README.md",
            "CONTRIBUTING.md",
            "SECURITY.md",
            "CHANGELOG.md",
            "demo/README.md",
        ] {
            let p = self.root.join(top);
            if p.is_file() {
                user_paths.push(p);
            }
        }
        let user_dir = self.root.join("docs/user");
        if user_dir.is_dir() {
            user_paths.extend(files(&[user_dir], &|p| {
                p.extension().is_some_and(|e| e == "md")
            })?);
        }
        let mut leak_report = Vec::new();
        for path in &user_paths {
            let src = Source::text(self.root, path)?;
            leak_report.extend(user_doc_leaks(&src).into_iter().map(|l| src.report(l)));
        }
        if !leak_report.is_empty() {
            return Err(format!(
                "internal record ID, crate name, or engine jargon in user-facing docs:\n{}",
                leak_report.join("\n")
            ));
        }

        let link_paths = files(&[self.root.to_path_buf()], &|p| {
            p.extension().is_some_and(|e| e == "md")
        })?;
        const MAX_LIVING_SPEC_LINES: usize = 450;
        let mut ws_syms = WorkspaceSymbols::build(self.root)?;
        let mut anchor_cache = HashMap::new();
        let mut control = Vec::new();
        let mut md_syntax = Vec::new();
        let mut broken = Vec::new();
        let mut unlinked = Vec::new();
        let mut unlinked_sources = Vec::new();
        let mut unverified_symbols = Vec::new();
        let mut oversized_specs = Vec::new();
        for path in &link_paths {
            let src = Source::text(self.root, path)?;
            if !src.rel.starts_with("tests/fixtures/") {
                md_syntax.extend(markdown_syntax_errors(&src));
            }
            if src.rel.starts_with("docs/internals/") {
                let content_lines = living_spec_content_lines(&src.lines);
                if content_lines > MAX_LIVING_SPEC_LINES {
                    oversized_specs.push(format!(
                        "{}: {} content lines exceeds living-spec cap of {MAX_LIVING_SPEC_LINES} lines (excluding blank lines and mermaid blocks; condense in place or split into focused subsystem specs)",
                        src.rel,
                        content_lines
                    ));
                }
                unlinked_sources.extend(unlinked_source_refs(&src));
                unverified_symbols.extend(unverified_symbol_refs(&src, &ws_syms));
            }
            for (idx, line) in src.lines.iter().enumerate() {
                if let Some(b) = line
                    .bytes()
                    .find(|&b| (b < 0x20 && b != b'\t') || b == 0x7f)
                {
                    control.push(format!(
                        "{}:{}: raw ASCII control byte 0x{b:02x} in markdown",
                        src.rel,
                        idx + 1
                    ));
                }
            }
            broken.extend(broken_links(
                self.root,
                path,
                &src,
                &mut anchor_cache,
                &mut ws_syms,
            )?);
            if src.rel != "docs/adr/template.md" && !src.rel.starts_with("tests/fixtures/") {
                let self_adr = src
                    .rel
                    .strip_prefix("docs/adr/")
                    .filter(|name| {
                        name.len() > 5
                            && name.as_bytes()[..4].iter().all(u8::is_ascii_digit)
                            && name.as_bytes()[4] == b'-'
                    })
                    .map(|name| format!("ADR-{}", &name[..4]));
                unlinked.extend(unlinked_adr_refs(&src, self_adr.as_deref()));
            }
        }
        if !control.is_empty() {
            return Err(format!(
                "raw ASCII control byte(s) in markdown (breaks GitHub Markdown rendering):\n{}",
                control.join("\n")
            ));
        }
        if !md_syntax.is_empty() {
            return Err(format!(
                "markdown syntax error(s) (pulldown-cmark GFM validation):\n{}",
                md_syntax.join("\n")
            ));
        }
        if !broken.is_empty() {
            return Err(format!(
                "broken or escaping markdown link(s):\n{}",
                broken.join("\n")
            ));
        }
        if !unlinked.is_empty() {
            return Err(format!(
                "unlinked ADR-NNNN reference(s) in markdown:\n{}",
                unlinked.join("\n")
            ));
        }
        if !unlinked_sources.is_empty() {
            return Err(format!(
                "unlinked source/config path(s) in docs/internals/ (link every path so existence is verified):\n{}",
                unlinked_sources.join("\n")
            ));
        }
        if !unverified_symbols.is_empty() {
            return Err(format!(
                "unverified Rust symbol reference(s) in docs/internals/ (update stale symbol names to match current code):\n{}",
                unverified_symbols.join("\n")
            ));
        }
        if !oversized_specs.is_empty() {
            return Err(format!(
                "oversized living specification(s) under docs/internals/:\n{}",
                oversized_specs.join("\n")
            ));
        }
        println!(
            "check-disallowed: user docs ok ({} user files, {} link-checked files; fixture: {fixture} flagged)",
            user_paths.len(),
            link_paths.len()
        );
        Ok(())
    }

    /// ADR-0019 / ADR-0119: every raw `std::sync::{Mutex, RwLock}` constructor and every
    /// `std::sync::RwLock` type in engine/server production code must carry an explicit
    /// `// lock: <rank or justification>` marker (prefer `rizzdb_sync::sync` or `locks::ranked`).
    pub(super) fn std_locks(&self) -> Res<()> {
        let fixture = self.fixture("std-locks", &["locks/std_locks.rs"], &std_locks)?;
        let mut dirs = Vec::new();
        for name in [
            "rizzdb-core",
            "rizzdb-sync",
            "rizzdb-sql",
            "rizzdb-log",
            "rizzdb-lsm",
            "rizzdb-store",
            "rizzdb-index",
            "rizzdb-seg",
            "rizzdb-txn",
            "rizzdb-funcs",
            "rizzdb-exec",
            "rizzdb-query",
            "rizzdb",
            "rizzdb-server",
        ] {
            let dir = self.root.join("crates").join(name).join("src");
            if !dir.is_dir() {
                return Err(format!(
                    "the std-locks check's directory crates/{name}/src does not exist"
                ));
            }
            dirs.push(dir);
        }
        let sync_wrapper = self.root.join("crates/rizzdb-sync/src/sync.rs");
        let paths = self.non_empty(
            "std-locks",
            files(&dirs, &|p| {
                is_production_name(p)
                    && p != sync_wrapper
                    && p.file_name().is_none_or(|n| n != "testing.rs")
                    && !p.components().any(|c| c.as_os_str() == "testing")
            })?,
        )?;
        self.scan(
            &paths,
            "raw std::sync::{Mutex, RwLock} in engine/server code without a '// lock:' rank/leaf justification (ADR-0019)",
            &std_locks,
        )?;
        println!(
            "check-disallowed: std locks ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }
    /// docs/internals/sql-and-types.md: outside `crates/rizzdb-sql/src/limits.rs`, no production code names a
    /// `MAX_*` query limit constant.
    pub(super) fn query_limits(&self) -> Res<()> {
        let fixture = self.fixture("query-limits", &["limits/uses.rs"], &limit_uses)?;
        let limits = self.root.join("crates/rizzdb-sql/src/limits.rs");
        if !limits.is_file() {
            return Err(
                "the query-limits check's table crates/rizzdb-sql/src/limits.rs does not exist (moved? update its scope)"
                    .to_owned(),
            );
        }
        let mut dirs = Vec::new();
        for name in ["rizzdb-sql", "rizzdb-exec", "rizzdb-query", "rizzdb-server"] {
            let dir = self.root.join("crates").join(name).join("src");
            if !dir.is_dir() {
                return Err(format!(
                    "the query-limits check's directory crates/{name}/src does not exist"
                ));
            }
            dirs.push(dir);
        }
        let paths = self.non_empty(
            "query-limits",
            files(&dirs, &|p| is_production_name(p) && p != limits)?,
        )?;
        self.scan(
            &paths,
            "a MAX_* query limit named outside crates/rizzdb-sql/src/limits.rs (check through rizzdb_sql::Limit; docs/internals/sql-and-types.md)",
            &limit_uses,
        )?;
        println!(
            "check-disallowed: query limits ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    /// ADR-0062 / docs/internals/sql-and-types.md: a join's scoping rules are `BindScope`'s alone.
    pub(super) fn scope_rules(&self) -> Res<()> {
        let fixture = self.fixture("scope-rules", &["scope/rules.rs"], &scope_rules)?;
        let ir = self.root.join("crates/rizzdb-sql/src/ir/scope.rs");
        if !ir.is_file() {
            return Err(
                "the scope-rules check's namespace crates/rizzdb-sql/src/ir/scope.rs does not exist (moved? update its scope)"
                    .to_owned(),
            );
        }
        let mut dirs = Vec::new();
        for name in ["rizzdb-sql", "rizzdb-exec", "rizzdb-query", "rizzdb-server"] {
            let dir = self.root.join("crates").join(name).join("src");
            if !dir.is_dir() {
                return Err(format!(
                    "the scope-rules check's directory crates/{name}/src does not exist"
                ));
            }
            dirs.push(dir);
        }
        let paths = self.non_empty(
            "scope-rules",
            files(&dirs, &|p| is_production_name(p) && p != ir)?,
        )?;
        self.scan(
            &paths,
            "a join scoping rule outside BindScope (resolve through push_join / close_join / star / resolve_local, or mark '// scope: <why>'; ADR-0062, docs/internals/sql-and-types.md)",
            &scope_rules,
        )?;
        println!(
            "check-disallowed: scope rules ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    /// ADR-0080: production code of the execution and storage crates keeps no per-statement
    /// state in a thread-local; each remaining one carries a `// thread-local:` reason.
    pub(super) fn thread_local_state(&self) -> Res<()> {
        let fixture = self.fixture("thread-locals", &["thread_locals/uses.rs"], &thread_locals)?;
        let mut dirs = Vec::new();
        for name in THREAD_LOCAL_CRATES {
            let dir = self.root.join("crates").join(name).join("src");
            if !dir.is_dir() {
                return Err(format!(
                    "the thread-locals check's directory crates/{name}/src does not exist"
                ));
            }
            dirs.push(dir);
        }
        let paths = self.non_empty("thread-locals", files(&dirs, &is_production_name)?)?;
        self.scan(
            &paths,
            "a thread_local! in an execution or storage crate without a '// thread-local: <why it holds no per-statement state>' marker (pass the statement explicitly; ADR-0080)",
            &thread_locals,
        )?;
        println!(
            "check-disallowed: thread-locals ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    /// ADR-0080 / ADR-0119 / docs/internals/query-execution.md: production code of the crates above `rizzdb-txn` reads ranges through
    /// the streaming cursors; each remaining whole-range read carries a `// whole-read:` reason.
    pub(super) fn whole_range_reads(&self) -> Res<()> {
        let fixture = self.fixture("whole-reads", &["reads/whole.rs"], &whole_reads)?;
        let mut dirs = Vec::new();
        for name in ["rizzdb-exec", "rizzdb-query", "rizzdb-server", "rizzdb"] {
            let dir = self.root.join("crates").join(name).join("src");
            if !dir.is_dir() {
                return Err(format!(
                    "the whole-reads check's directory crates/{name}/src does not exist"
                ));
            }
            dirs.push(dir);
        }
        let paths = self.non_empty("whole-reads", files(&dirs, &is_production_name)?)?;
        self.scan(
            &paths,
            "a whole-range read outside rizzdb-txn without a '// whole-read: <why it is bounded>' marker (stream through scan_range_stream / index_ranges_stream; ADR-0080, docs/internals/query-execution.md)",
            &whole_reads,
        )?;
        println!(
            "check-disallowed: whole-range reads ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    /// ADR-0089 / ADR-0119: crate-wide opt-out enforcement across query, execution, index,
    /// transaction, and storage crates — out-of-row `.blb` values must be resolved through
    /// pre-I/O `ReadBudget` helpers rather than raw `.read_blob(`, `.resolve_all(`, or unbudgeted
    /// `blobs::resolve_*`.
    pub(super) fn budgeted_blob_reads(&self) -> Res<()> {
        let fixture = self.fixture(
            "budgeted-blob-reads",
            &["reads/unbudgeted_blobs.rs"],
            &unbudgeted_blob_reads,
        )?;
        let mut dirs = Vec::new();
        for name in [
            "rizzdb-lsm",
            "rizzdb-store",
            "rizzdb-index",
            "rizzdb-seg",
            "rizzdb-txn",
            "rizzdb-exec",
            "rizzdb-query",
            "rizzdb",
            "rizzdb-server",
        ] {
            let dir = self.root.join("crates").join(name).join("src");
            if !dir.is_dir() {
                return Err(format!(
                    "budgeted-blob-reads directory crates/{name}/src does not exist"
                ));
            }
            dirs.push(dir);
        }
        // Minimal explicit allowlist: files that define budgeted blob helpers or run
        // offline/maintenance/write-path blob validation outside query ReadBudget.
        let allowlist = [
            "crates/rizzdb-store/src/blobs.rs",
            "crates/rizzdb-txn/src/verify/raw.rs",
            "crates/rizzdb-txn/src/verify/offline.rs",
        ];
        let paths = self.non_empty(
            "budgeted-blob-reads",
            files(&dirs, &|p| {
                is_production_name(p)
                    && p.file_name().is_none_or(|n| n != "testing.rs")
                    && !p.components().any(|c| c.as_os_str() == "testing")
                    && !allowlist.iter().any(|rel| p.ends_with(rel))
            })?,
        )?;
        self.scan(
            &paths,
            "an unbudgeted out-of-row blob read in a production crate (use resolve_*_budgeted or Txn::resolve_*; ADR-0089)",
            &unbudgeted_blob_reads,
        )?;
        println!(
            "check-disallowed: budgeted blob reads ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    /// Canonical value semantics: outside `crates/rizzdb-core/src`, engine/server production code
    /// must go through `rizzdb_core::SqlSetKey` and `CastTarget`/`CastRegistry` rather than
    /// calling `sql_set_eq`/`sql_set_hash`, retired `PG_CAST_*` shims, or ad-hoc
    /// `Value::float(... as f64)` conversions.
    pub(super) fn canonical_semantics(&self) -> Res<()> {
        let fixture = self.fixture(
            "canonical-semantics",
            &["semantics/canonical.rs"],
            &canonical_semantics,
        )?;
        let mut dirs = Vec::new();
        for name in [
            "rizzdb-sql",
            "rizzdb-funcs",
            "rizzdb-exec",
            "rizzdb-log",
            "rizzdb-lsm",
            "rizzdb-store",
            "rizzdb-index",
            "rizzdb-seg",
            "rizzdb-txn",
            "rizzdb-query",
            "rizzdb-server",
        ] {
            let dir = self.root.join("crates").join(name).join("src");
            if !dir.is_dir() {
                return Err(format!(
                    "the canonical-semantics check's directory crates/{name}/src does not exist"
                ));
            }
            dirs.push(dir);
        }
        let paths = self.non_empty(
            "canonical-semantics",
            files(&dirs, &|p| {
                is_production_name(p)
                    && p.file_name().is_none_or(|n| n != "testing.rs")
                    && !p.components().any(|c| c.as_os_str() == "testing")
            })?,
        )?;
        self.scan(
            &paths,
            "duplicate SQL set equality/hashing, retired PG_CAST_* shim, or ad-hoc Value::float(... as f64) outside rizzdb-core (use rizzdb_core::semantics)",
            &canonical_semantics,
        )?;
        println!(
            "check-disallowed: canonical semantics ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    /// Archived nextest runs (`--archive-file`) relocate compiled binaries and bake stale build
    /// paths into `env!("CARGO_BIN_EXE_*")`; tests spawning workspace binaries must check
    /// `NEXTEST_BIN_EXE_<bin>` first.
    pub(super) fn bin_exe(&self) -> Res<()> {
        let fixture = self.fixture("bin-exe", &["bin_exe/uses.rs"], &bare_cargo_bin_exe)?;
        let fixtures = self.root.join("tests/fixtures");
        let paths = self.non_empty(
            "bin-exe",
            files(&[self.root.join("crates"), self.root.join("tests")], &|p| {
                is_rust(p) && !p.starts_with(&fixtures)
            })?,
        )?;
        self.scan(
            &paths,
            "bare env!(\"CARGO_BIN_EXE_<bin>\") without a NEXTEST_BIN_EXE_<bin> lookup (breaks --archive-file nextest runs)",
            &bare_cargo_bin_exe,
        )?;
        println!(
            "check-disallowed: bin exe lookups ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    /// `ADR-0113` / `ADR-0119`: enforces workspace memory-accounting invariants statically across
    /// production code (fail-closed on `syn` parse errors):
    /// 1. Bans `MemoryManager::unlimited`, `MemoryManager::new`, `QueryMemoryPool::new`, and
    ///    unmarked `*_mandatory` allocations.
    /// 2. Forbids `_ =>` and catch-all ident wildcards inside integer-returning `*_bytes` /
    ///    `approx_bytes` estimators across all production crates.
    /// 3. Flags unclamped dynamic allocations (`with_capacity`, repeat-form `vec![x; n]`,
    ///    `.resize`/`.resize_with`, `.reserve`/`.reserve_exact`) across data-path and
    ///    untrusted-input crates (`rizzdb-sql`, `rizzdb-wire`, and runtime crates).
    pub(super) fn memory_accounting(&self) -> Res<()> {
        // 1. Method bans across all production crates (excluding rizzdb-bench and the defining
        //    impls of `MemoryManager` and `QueryMemoryPool::new`).
        let methods_fixture = self.fixture(
            "memory-methods",
            &["memory/methods.rs"],
            &memory_method_bans,
        )?;
        let bench = self.root.join("crates/rizzdb-bench");
        let demo = self.root.join("demo/shop");
        let defining = [
            self.root.join("crates/rizzdb-core/src/memory/mod.rs"),
            self.root.join("crates/rizzdb-query/src/budget.rs"),
            // Standalone offline verifier has no live Engine/MemoryManager instance.
            self.root.join("crates/rizzdb-txn/src/verify/offline.rs"),
        ];
        let method_paths = self.non_empty(
            "memory-methods",
            files(&crate_srcs(self.root)?, &|p| {
                is_production_name(p)
                    && !p.starts_with(&bench)
                    && !p.starts_with(&demo)
                    && !defining.iter().any(|d| d == p)
                    && p.file_name().is_none_or(|n| n != "testing.rs")
                    && !p.components().any(|c| c.as_os_str() == "testing")
            })?,
        )?;
        self.scan(
            &method_paths,
            "MemoryManager::unlimited, MemoryManager::new, QueryMemoryPool::new, or unmarked *_mandatory call in production code (ADR-0113)",
            &memory_method_bans,
        )?;

        // 2. Exhaustive byte estimators across all production engine/server crates.
        let wild_fixture = self.fixture_fallible(
            "byte-estimator-wildcards",
            &["memory/wildcards.rs"],
            &byte_estimator_wildcards,
        )?;
        let estimator_paths = self.non_empty(
            "byte-estimator-wildcards",
            files(&crate_srcs(self.root)?, &|p| {
                is_production_name(p)
                    && !p.starts_with(&bench)
                    && !p.starts_with(&demo)
                    && p.file_name().is_none_or(|n| n != "testing.rs")
                    && !p.components().any(|c| c.as_os_str() == "testing")
            })?,
        )?;
        self.scan_fallible(
            &estimator_paths,
            "wildcard `_ =>` or catch-all ident arm inside integer-returning `*_bytes` / `approx_bytes` estimator (ADR-0113, ADR-0119)",
            &byte_estimator_wildcards,
        )?;

        // 3. Unclamped dynamic allocations across data-path and untrusted-input crates.
        let alloc_fixture = self.fixture_fallible(
            "dynamic-alloc",
            &["memory/dynamic_alloc.rs"],
            &unbounded_dynamic_allocations,
        )?;
        let alloc_crates = [
            "rizzdb-funcs",
            "rizzdb-exec",
            "rizzdb-query",
            "rizzdb-lsm",
            "rizzdb-txn",
            "rizzdb-seg",
            "rizzdb-store",
            "rizzdb-index",
            "rizzdb-server",
            "rizzdb-sql",
            "rizzdb-wire",
            "rizzdb",
        ];
        // Small explicit allowlist of non-data-path files (EXPLAIN formatting, reference test
        // store, offline verification helpers, DST simulation executors, diagnostic event maps).
        let alloc_allowlist = [
            "crates/rizzdb-exec/src/explain.rs",
            "crates/rizzdb-store/src/reference.rs",
            "crates/rizzdb-txn/src/verify/mod.rs",
            "crates/rizzdb-txn/src/verify/cross.rs",
            "crates/rizzdb-txn/src/verify/raw.rs",
            "crates/rizzdb-txn/src/executor/sim.rs",
            "crates/rizzdb-txn/src/executor/seeded.rs",
            "crates/rizzdb-txn/src/checkpoint_capture.rs",
            "crates/rizzdb-txn/src/events.rs",
        ];
        let mut alloc_dirs = Vec::new();
        for name in alloc_crates {
            let dir = self.root.join("crates").join(name).join("src");
            if !dir.is_dir() {
                return Err(format!(
                    "the memory-accounting check's directory crates/{name}/src does not exist"
                ));
            }
            alloc_dirs.push(dir);
        }
        let alloc_paths = self.non_empty(
            "dynamic-alloc",
            files(&alloc_dirs, &|p| {
                is_production_name(p)
                    && p.file_name().is_none_or(|n| n != "testing.rs")
                    && !p.components().any(|c| c.as_os_str() == "testing")
                    && !alloc_allowlist.iter().any(|rel| p.ends_with(rel))
            })?,
        )?;
        self.scan_fallible(
            &alloc_paths,
            "unclamped dynamic allocation (`with_capacity`, `vec![x; n]`, `.resize`/`.resize_with`, `.reserve`/`.reserve_exact`) in data-path or untrusted-input crate (clamp with `.min`/`.clamp`, use Tracked*/Accounting*, or add `// alloc-bounded: <reason>`; ADR-0113)",
            &unbounded_dynamic_allocations,
        )?;

        // 4. Unmetered `JsonTape::parse(...)`, `.decode_values()`, and `parse_pg_array(...)` calls
        //    across production code.
        let decode_fixture = self.fixture_fallible(
            "unmetered-decodes",
            &["memory/unmetered_decodes.rs"],
            &unmetered_decode_calls,
        )?;
        self.scan_fallible(
            &estimator_paths,
            "unmetered `JsonTape::parse(...)`, `.decode_values()`, or `parse_pg_array(...)` in production code (use `parse_tracked` / `decode_values_metered` / `decode_values_with_hooks` / `parse_pg_array_with_hooks` / `parse_pg_array_metered`, or bound and mark `// alloc-bounded: <reason>`; ADR-0105, ADR-0113)",
            &unmetered_decode_calls,
        )?;

        println!(
            "check-disallowed: memory accounting ok (methods: {} files [fixture: {methods_fixture}]; wildcards: {} files [fixture: {wild_fixture}]; dynamic_alloc: {} files [fixture: {alloc_fixture}]; unmetered_decodes: {} files [fixture: {decode_fixture}])",
            method_paths.len(),
            estimator_paths.len(),
            alloc_paths.len(),
            estimator_paths.len(),
        );
        Ok(())
    }

    /// docs/internals/sql-and-types.md: recursive functions over untrusted AST, JSON, SQL, and expression
    /// trees must take an explicit `DepthBudget`, call a `DepthBudget`-backed `with_depth` /
    /// `enter` / `try_enter` guard, or carry a `// recursion-bounded: <reason>` marker.
    pub(super) fn recursion_budgets(&self) -> Res<()> {
        let fixture = self.fixture(
            "recursion-budgets",
            &["recursion/unbounded.rs"],
            &unbounded_recursion,
        )?;
        let dirs = [
            self.root.join("crates/rizzdb-core/src/json"),
            self.root.join("crates/rizzdb-sql/src"),
            self.root.join("crates/rizzdb-exec/src/vector"),
        ];
        let mut paths = files(&dirs, &is_production_name)?;
        let extra = [
            self.root.join("crates/rizzdb-core/src/ast.rs"),
            self.root.join("crates/rizzdb-exec/src/expr.rs"),
        ];
        for p in extra {
            if p.is_file() {
                paths.push(p);
            }
        }
        paths.sort();
        let paths = self.non_empty("recursion-budgets", paths)?;
        self.scan(
            &paths,
            "recursive function on untrusted AST/JSON/SQL/eval path lacks DepthBudget or `// recursion-bounded: <reason>` (docs/internals/sql-and-types.md)",
            &unbounded_recursion,
        )?;
        println!(
            "check-disallowed: recursion budgets ok ({} files [fixture: {fixture}])",
            paths.len()
        );
        Ok(())
    }

    /// ADR-0119 / ADR-0126: govern production `allow|expect|cfg_attr(..., allow|expect)`
    /// for `disallowed_methods`/`disallowed_types` via an explicit per-file allowlist, and
    /// forbid production suppressions of `result_large_err`/`unwrap_used`/`todo`/`unimplemented`/
    /// `dbg_macro`/`undocumented_unsafe_blocks` with zero allowlist.
    pub(super) fn disallowed_allows(&self) -> Res<()> {
        let fixture = self.fixture_fallible(
            "disallowed-allows",
            &["disallowed_allows/uses.rs"],
            &disallowed_allow_attrs,
        )?;
        let forbidden_fixture = self.fixture_fallible(
            "forbidden-prod-lints",
            &["disallowed_allows/forbidden.rs"],
            &forbidden_prod_lint_attrs,
        )?;
        let bench = self.root.join("crates/rizzdb-bench");
        let demo = self.root.join("demo/shop");
        let all_paths = self.non_empty(
            "disallowed-allows",
            files(&crate_srcs(self.root)?, &|p| {
                is_production_name(p)
                    && !p.starts_with(&bench)
                    && !p.starts_with(&demo)
                    && p.file_name().is_none_or(|n| n != "testing.rs")
                    && !p
                        .components()
                        .any(|c| c.as_os_str() == "testing" || c.as_os_str() == "loom_read_guard")
            })?,
        )?;

        let mut violations = Vec::new();
        let mut forbidden_violations = Vec::new();
        let mut active_allowlist = BTreeSet::new();
        for path in &all_paths {
            let src = self.rust(path)?;
            let hits = disallowed_allow_attrs(&src)?;
            if !hits.is_empty() {
                if DISALLOWED_ALLOW_FILES
                    .iter()
                    .any(|&(rel, _)| rel == src.rel.as_str())
                {
                    active_allowlist.insert(src.rel.clone());
                } else {
                    violations.extend(hits.into_iter().map(|l| src.report(l)));
                }
            }
            let fhits = forbidden_prod_lint_attrs(&src)?;
            if !fhits.is_empty() {
                forbidden_violations.extend(fhits.into_iter().map(|l| src.report(l)));
            }
        }
        let stale: Vec<&str> = DISALLOWED_ALLOW_FILES
            .iter()
            .filter(|&&(rel, _)| !active_allowlist.contains(rel))
            .map(|&(rel, _)| rel)
            .collect();
        if !violations.is_empty() {
            return Err(format!(
                "unallowlisted allow/expect(clippy::disallowed_methods|disallowed_types) in production code (ADR-0119):\n{}",
                violations.join("\n")
            ));
        }
        if !forbidden_violations.is_empty() {
            return Err(format!(
                "forbidden production lint suppression (result_large_err|unwrap_used|todo|unimplemented|dbg_macro|undocumented_unsafe_blocks):\n{}",
                forbidden_violations.join("\n")
            ));
        }
        if !stale.is_empty() {
            return Err(format!(
                "stale entries in DISALLOWED_ALLOW_FILES (no longer use disallowed_methods/types allow; remove from trait_rules.rs):\n{}",
                stale.join("\n")
            ));
        }
        println!(
            "check-disallowed: disallowed-methods/types & forbidden prod lints ok ({} files, {} allowlisted; fixtures: {fixture}, {forbidden_fixture} flagged)",
            all_paths.len(),
            active_allowlist.len()
        );
        Ok(())
    }

    /// ADR-0119: fail-closed static trait-conformance registry and wrapper-forwarding completeness
    /// gate across workspace crates.
    pub(super) fn trait_conformance(&self) -> Res<()> {
        let conf_fixture =
            self.fixture_fallible("trait-conformance", &["traits/conformance.rs"], &|src| {
                check_trait_impls_in_source(src, "RegulatedTrait", &["EnrolledImpl"])
            })?;
        let wrap_fixture_path = self
            .root
            .join("tests/fixtures/traits/wrapper_forwarding.rs");
        let wrap_src = Source::rust(self.root, &wrap_fixture_path)?;
        let good_missing = check_wrapper_forwarding_in_source(
            &wrap_src,
            "SampleSeam",
            &wrap_src,
            "GoodWrapper",
            &[],
        )?;
        if !good_missing.is_empty() {
            return Err(format!(
                "wrapper-forwarding fixture GoodWrapper unexpectedly flagged: {good_missing:?}"
            ));
        }
        let bad_missing = check_wrapper_forwarding_in_source(
            &wrap_src,
            "SampleSeam",
            &wrap_src,
            "BadWrapper",
            &[],
        )?;
        if bad_missing != ["defaulted_hint", "extra_default"] {
            return Err(format!(
                "wrapper-forwarding fixture BadWrapper expected [defaulted_hint, extra_default], got {bad_missing:?}"
            ));
        }

        // Scan all production & shared test-infra files under `crates/*/src/`, `tests/model/src/`,
        // and `crates/rizzdb-txn/tests/common/`.
        let mut dirs = crate_srcs(self.root)?;
        for extra in ["tests/model/src", "crates/rizzdb-txn/tests/common"] {
            let dir = self.root.join(extra);
            if dir.is_dir() {
                dirs.push(dir);
            }
        }
        let paths = self.non_empty("trait-conformance", files(&dirs, &is_production_name)?)?;
        let mut sources = Vec::with_capacity(paths.len());
        for path in &paths {
            sources.push(self.rust(path)?);
        }
        let (trait_count, enrolled_count) = verify_regulated_traits(self.root, &sources)?;

        let mut wrapper_errors = Vec::new();
        for spec in FORWARDING_WRAPPERS {
            let trait_src = self.rust(&self.root.join(spec.trait_file))?;
            let impl_src = self.rust(&self.root.join(spec.wrapper_file))?;
            let missing = check_wrapper_forwarding_in_source(
                &trait_src,
                spec.trait_name,
                &impl_src,
                spec.wrapper_type,
                spec.allowed_omissions,
            )?;
            if !missing.is_empty() {
                wrapper_errors.push(format!(
                    "{}: wrapper `{}` for trait `{}` omits method(s): {}",
                    spec.wrapper_file,
                    spec.wrapper_type,
                    spec.trait_name,
                    missing.join(", ")
                ));
            }
        }
        if !wrapper_errors.is_empty() {
            return Err(format!(
                "wrapper-forwarding completeness violations (ADR-0119):\n{}",
                wrapper_errors.join("\n")
            ));
        }
        println!(
            "check-disallowed: trait conformance ok ({trait_count} traits, {enrolled_count} enrolled impls, {} wrappers; fixture: {conf_fixture} flagged)",
            FORWARDING_WRAPPERS.len()
        );
        Ok(())
    }

    fn prod_lib_files(&self, name: &str) -> Res<Vec<PathBuf>> {
        let bench = self.root.join("crates/rizzdb-bench");
        let demo = self.root.join("demo/shop");
        self.non_empty(
            name,
            files(&crate_srcs(self.root)?, &|p| {
                is_production_name(p)
                    && !p.starts_with(&bench)
                    && !p.starts_with(&demo)
                    && p.file_name().is_none_or(|n| n != "testing.rs")
                    && !p.components().any(|c| {
                        let s = c.as_os_str();
                        s == "testing" || s == "bin"
                    })
            })?,
        )
    }

    /// ADR-0126 / docs/internals/crates-and-errors.md: production library code across all workspace crates must return
    /// typed error enums/structs (`Copy` on low-level storage/wire decoders, `rizzdb_core::Error`
    /// or domain error enums elsewhere), never `Result<..., String>`.
    pub(super) fn result_string_errors(&self) -> Res<()> {
        let fixture = self.fixture_fallible(
            "result-string-errors",
            &["errors/result_string.rs"],
            &result_string_errors,
        )?;
        let paths = self.prod_lib_files("result-string-errors")?;
        self.scan_fallible(
            &paths,
            "Result<..., String> in production library code; use a typed error enum or rizzdb_core::Error instead (ADR-0126, docs/internals/crates-and-errors.md)",
            &result_string_errors,
        )?;
        println!(
            "check-disallowed: typed errors ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    /// ADR-0125: production library code must match typed error variants/kinds rather than
    /// substring-matching `Error` message/reason prose or `<err>.to_string()`.
    pub(super) fn error_string_matching(&self) -> Res<()> {
        let fixture = self.fixture_fallible(
            "error-string-matching",
            &["errors/string_matching.rs"],
            &error_string_matching,
        )?;
        let paths = self.prod_lib_files("error-string-matching")?;
        self.scan_fallible(
            &paths,
            "string matching on Error prose in production library code; classify with typed Error variants/kinds instead (ADR-0125)",
            &error_string_matching,
        )?;
        println!(
            "check-disallowed: error string matching ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    /// ADR-0125 / ADR-0126: error classifiers (`sqlstate`, `classify_*_err`, `classify_*_error`)
    /// must match `Error` variants exhaustively without `_ =>` or catch-all ident arms.
    pub(super) fn error_classifier_wildcards(&self) -> Res<()> {
        let fixture = self.fixture_fallible(
            "error-classifier-wildcards",
            &["errors/classifier_wildcards.rs"],
            &error_classifier_wildcards,
        )?;
        let paths = self.prod_lib_files("error-classifier-wildcards")?;
        self.scan_fallible(
            &paths,
            "wildcard or catch-all match arm over Error in error classifier; match all Error variants exhaustively",
            &error_classifier_wildcards,
        )?;
        println!(
            "check-disallowed: exhaustive error classifiers ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    /// ADR-0019 (amended): production library code outside `rizzdb-sync` must use typed ranked
    /// locks (`RankedMutex`, `RankedEngineMutex`, `RankedRwLock`, `KeyedRanked*`) or `LockStats`
    /// rather than direct unranked `rizzdb_sync::sync::{lock, engine_lock, read, write}` calls
    /// or raw `EngineMutex` declarations.
    pub(super) fn unranked_sync_locks(&self) -> Res<()> {
        let fixture = self.fixture_fallible(
            "unranked-sync-locks",
            &["locks/unranked_sync.rs"],
            &unranked_sync_locks,
        )?;
        let sync_crate = self.root.join("crates/rizzdb-sync");
        let sim_exec = self.root.join("crates/rizzdb-txn/src/executor/sim.rs");
        let paths: Vec<PathBuf> = self
            .prod_lib_files("unranked-sync-locks")?
            .into_iter()
            .filter(|p| {
                !p.starts_with(&sync_crate)
                    && p != &sim_exec
                    && !p.components().any(|c| c.as_os_str() == "loom_read_guard")
            })
            .collect();
        self.scan_fallible(
            &paths,
            "unranked rizzdb_sync::sync lock or raw EngineMutex in production code; use RankedMutex/RankedEngineMutex/RankedRwLock or LockStats (ADR-0019)",
            &unranked_sync_locks,
        )?;
        println!(
            "check-disallowed: ranked sync locks ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }
}
