//! Documentation hygiene rules for `cargo xtask check-disallowed`:
//!
//! 1. User-facing documentation (`README.md`, `CONTRIBUTING.md`, `SECURITY.md`, `CHANGELOG.md`,
//!    `docs/user/**/*.md`) must stay free of internal engineering jargon, record/history IDs
//!    (`ADR-NNNN`, `MS-NNNN`, `IS-XXXX`, `ISS-XXXX`, `Phase N`), internal workspace crate names,
//!    and internal on-disk file extensions.
//! 2. Local relative markdown links in living docs (`README.md`, `CONTRIBUTING.md`, `SECURITY.md`,
//!    `CHANGELOG.md`, `docs/**/*.md`) must point to existing paths inside the repository.

use super::{Res, Source, WorkspaceSymbols, has_word};
use std::collections::BTreeSet;
use std::path::Path;

const INTERNAL_CRATES: &[&str] = &[
    "rizzdb-core",
    "rizzdb-log",
    "rizzdb-sync",
    "rizzdb-lsm",
    "rizzdb-store",
    "rizzdb-index",
    "rizzdb-seg",
    "rizzdb-txn",
    "rizzdb-sql",
    "rizzdb-funcs",
    "rizzdb-exec",
    "rizzdb-query",
    "rizzdb-bench",
    "rizzdb-events",
    "rizzdb-otel",
    "rizzdb-http",
];

const INTERNAL_WORDS: &[&str] = &[
    "ADR-NNNN",
    "MS-NNNN",
    "EP-NNNN",
    "IS-XXXX",
    "TK-XXXX",
    "ISS-XXXX",
    "SimVfs",
    "SimClock",
    "PhysicalType",
    "Tree::Keys",
    "PinPolicy",
    "QueryMemoryPool",
    "JsonShredded",
    "unsafe_code",
    "xtask",
    "nextest",
    "cargo-fuzz",
];

const INTERNAL_EXTS: &[&str] = &[".run", ".seg", ".blb"];

fn ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn has_internal_ext(line: &str) -> bool {
    for ext in INTERNAL_EXTS {
        for (at, _) in line.match_indices(ext) {
            let before_ok = line[..at]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
            let after_ok = line[at + ext.len()..]
                .chars()
                .next()
                .is_none_or(|c| !ident_char(c));
            if before_ok && after_ok {
                return true;
            }
        }
    }
    false
}

/// Lines in a user-facing markdown file that leak internal IDs, crate names, or engine jargon.
pub(crate) fn user_doc_leaks(src: &Source) -> BTreeSet<usize> {
    let allow_demo_crate = src.rel.ends_with("demo-shop.md");
    let mut bad = BTreeSet::new();
    for (idx, line) in src.lines.iter().enumerate() {
        let hit = !crate::refs::refs(line).is_empty()
            || INTERNAL_CRATES.iter().any(|c| has_word(line, c, "-"))
            || (!allow_demo_crate && has_word(line, "rizzdb-demo-shop", "-"))
            || INTERNAL_WORDS.iter().any(|w| has_word(line, w, ""))
            || has_internal_ext(line);
        if hit {
            bad.insert(idx + 1);
        }
    }
    bad
}

/// Extracts markdown links `(line_1based, label, raw_target)` from `src`, skipping
/// fenced code blocks and inline code spans. Handles both inline `[label](target)` links
/// and reference definitions `[id]: target` (empty label).
fn markdown_links(src: &Source) -> Vec<(usize, String, String)> {
    let mut out = Vec::new();
    let mut in_fence = false;
    for (idx, line) in src.lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        // Reference-style link definition: `[id]: target`
        if let Some(rest) = trimmed.strip_prefix('[')
            && let Some((_, after)) = rest.split_once("]:")
        {
            let raw = after.trim();
            let target = raw
                .strip_prefix('<')
                .and_then(|s| s.split_once('>').map(|(a, _)| a))
                .unwrap_or_else(|| raw.split_whitespace().next().unwrap_or(""));
            if !target.is_empty() {
                out.push((idx + 1, String::new(), target.to_owned()));
            }
            continue;
        }
        let bytes = line.as_bytes();
        let mut i = 0;
        let mut in_code = false;
        let mut open_bracket: Option<usize> = None;
        while i < bytes.len() {
            if bytes[i] == b'`' {
                in_code = !in_code;
                i += 1;
                continue;
            }
            if !in_code && bytes[i] == b'[' {
                open_bracket = Some(i);
                i += 1;
                continue;
            }
            if !in_code && bytes[i] == b']' {
                if bytes.get(i + 1) == Some(&b'(') {
                    let start = i + 2;
                    let mut depth = 1usize;
                    let mut j = start;
                    while j < bytes.len() && depth > 0 {
                        match bytes[j] {
                            b'(' => depth += 1,
                            b')' => depth -= 1,
                            _ => {}
                        }
                        if depth > 0 {
                            j += 1;
                        }
                    }
                    if depth == 0 {
                        let label = open_bracket
                            .map(|o| line[o + 1..i].trim().to_owned())
                            .unwrap_or_default();
                        let raw = line[start..j].trim();
                        let target = raw
                            .strip_prefix('<')
                            .and_then(|s| s.split_once('>').map(|(a, _)| a))
                            .unwrap_or_else(|| raw.split_whitespace().next().unwrap_or(""));
                        if !target.is_empty() {
                            out.push((idx + 1, label, target.to_owned()));
                        }
                        open_bracket = None;
                        i = j + 1;
                        continue;
                    }
                }
                open_bracket = None;
            }
            i += 1;
        }
    }
    out
}

/// Extracts raw markdown link targets `(line_1based, raw_target)` from `src`, skipping
/// fenced code blocks and inline code spans. Handles both inline `[text](target)` links
/// and reference definitions `[id]: target`.
#[cfg(test)]
pub(crate) fn markdown_link_targets(src: &Source) -> Vec<(usize, String)> {
    markdown_links(src)
        .into_iter()
        .map(|(line, _, target)| (line, target))
        .collect()
}

/// Computes the GitHub-compatible heading anchor slug for a Markdown heading line body.
fn github_heading_slug(heading: &str) -> String {
    let mut s = heading.trim().trim_end_matches('#').trim().to_owned();
    // Replace inline links `[label](url)` with `label`.
    while let Some(open) = s.find('[') {
        let Some(mid_rel) = s[open + 1..].find("](") else {
            break;
        };
        let mid = open + 1 + mid_rel;
        let Some(close_rel) = s[mid + 2..].find(')') else {
            break;
        };
        let close = mid + 2 + close_rel;
        let label = s[open + 1..mid].to_owned();
        s.replace_range(open..=close, &label);
    }
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch == '`' || ch == '*' || ch == '~' {
            continue;
        }
        if ch == ' ' {
            out.push('-');
        } else if ch.is_alphanumeric() || ch == '-' || ch == '_' {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

fn is_github_line_anchor(frag: &str) -> bool {
    let Some(rest) = frag.strip_prefix('L') else {
        return false;
    };
    let mut parts = rest.split('-');
    let Some(first) = parts.next() else {
        return false;
    };
    if first.is_empty() || !first.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match parts.next() {
        None => true,
        Some(second) => {
            parts.next().is_none()
                && second
                    .strip_prefix('L')
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        }
    }
}

fn heading_anchors(text: &str) -> BTreeSet<String> {
    let mut anchors = BTreeSet::new();
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut in_fence = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let hashes = line.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) && line.as_bytes().get(hashes) == Some(&b' ') {
            let base = github_heading_slug(&line[hashes + 1..]);
            let count = counts.entry(base.clone()).or_insert(0);
            if *count == 0 {
                anchors.insert(base);
            } else {
                anchors.insert(format!("{base}-{count}"));
            }
            *count += 1;
        }
        // Explicit HTML anchors `<a id="...">` / `<a name="...">`.
        for attr in ["id=\"", "id='", "name=\"", "name='"] {
            let quote = attr.as_bytes()[attr.len() - 1] as char;
            let mut rest = line;
            while let Some(pos) = rest.find(attr) {
                let after = &rest[pos + attr.len()..];
                if let Some(end) = after.find(quote) {
                    anchors.insert(after[..end].to_lowercase());
                    rest = &after[end + 1..];
                } else {
                    break;
                }
            }
        }
    }
    anchors
}

fn extract_symbol_label(label: &str) -> Option<&str> {
    let inner = label.strip_prefix('`')?.strip_suffix('`')?;
    if inner.contains('`') {
        return None;
    }
    let sym = inner.strip_suffix("()").unwrap_or(inner);
    if sym.is_empty() || sym.contains(['/', '.', ' ', '\t', '*', '<', '>']) {
        return None;
    }
    if sym.split("::").all(|seg| {
        let b = seg.as_bytes();
        !b.is_empty()
            && (b[0].is_ascii_alphabetic() || b[0] == b'_')
            && b.iter().all(|&c| c.is_ascii_alphanumeric() || c == b'_')
    }) {
        Some(sym)
    } else {
        None
    }
}

fn check_target_anchor(
    target_path: &Path,
    frag: &str,
    cache: &mut std::collections::HashMap<std::path::PathBuf, BTreeSet<String>>,
) -> bool {
    if is_github_line_anchor(frag) {
        return true;
    }
    let Some(ext) = target_path.extension().and_then(|e| e.to_str()) else {
        return true;
    };
    if ext == "rs" {
        return false;
    }
    if ext != "md" {
        return true;
    }
    let key = target_path
        .canonicalize()
        .unwrap_or_else(|_| target_path.to_path_buf());
    let anchors = cache.entry(key).or_insert_with(|| {
        std::fs::read_to_string(target_path)
            .map(|t| heading_anchors(&t))
            .unwrap_or_default()
    });
    anchors.contains(&frag.to_lowercase())
}

const SELF_REPO_URL_PREFIX: &str = "https://github.com/rizzhq/rizzdb/";

/// Reports broken, escaping, or anchor-mismatched markdown links in `path`.
/// Validates Markdown heading anchors (`*.md#heading`) and verifies that links to `.rs` files
/// carrying a backtick Rust symbol label (e.g. `` [`Reactor`](../../crates/.../reactor.rs) ``)
/// actually define that symbol in the target file.
pub(crate) fn broken_links(
    root: &Path,
    path: &Path,
    src: &Source,
    anchor_cache: &mut std::collections::HashMap<std::path::PathBuf, BTreeSet<String>>,
    syms: &mut WorkspaceSymbols,
) -> Res<Vec<String>> {
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    let canon_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut bad = Vec::new();
    for (line, label, target) in markdown_links(src) {
        if target.starts_with("mailto:") {
            continue;
        }
        if target.starts_with("file://") {
            bad.push(format!(
                "{}:{}: local file:// link is forbidden (`{target}`)",
                src.rel, line
            ));
            continue;
        }
        if let Some(rest) = target.strip_prefix(SELF_REPO_URL_PREFIX) {
            let (kind, after_main) = if let Some(s) = rest.strip_prefix("blob/main/") {
                ("blob", s)
            } else if let Some(s) = rest.strip_prefix("tree/main/") {
                ("tree", s)
            } else {
                continue;
            };
            let (path_q, frag) = match after_main.split_once('#') {
                Some((p, f)) => (p, Some(f)),
                None => (after_main, None),
            };
            let sub = path_q.split('?').next().unwrap_or("").trim_end_matches('/');
            let resolved = if sub.is_empty() {
                root.to_path_buf()
            } else {
                root.join(sub)
            };
            if !resolved.exists() {
                bad.push(format!(
                    "{}:{}: broken repository URL `{target}`",
                    src.rel, line
                ));
            } else if kind == "blob" && resolved.is_dir() {
                bad.push(format!(
                    "{}:{}: repository URL `{target}` uses `blob` for a directory (use `tree`)",
                    src.rel, line
                ));
            } else if kind == "tree" && resolved.is_file() {
                bad.push(format!(
                    "{}:{}: repository URL `{target}` uses `tree` for a file (use `blob`)",
                    src.rel, line
                ));
            } else if let Some(frag) = frag
                && !frag.is_empty()
                && !check_target_anchor(&resolved, frag, anchor_cache)
            {
                bad.push(format!(
                    "{}:{}: broken anchor `#{frag}` in `{target}`",
                    src.rel, line
                ));
            } else if resolved.extension().is_some_and(|e| e == "rs")
                && let Some(sym) = extract_symbol_label(&label)
                && !syms.check_rs_symbol(&resolved, sym)?
            {
                bad.push(format!(
                    "{}:{}: linked symbol `{sym}` not defined in `{target}`",
                    src.rel, line
                ));
            }
            continue;
        }
        if target.starts_with("http://") || target.starts_with("https://") {
            continue;
        }
        let (path_q, frag) = match target.split_once('#') {
            Some((p, f)) => (p, Some(f)),
            None => (target.as_str(), None),
        };
        let path_part = path_q.split('?').next().unwrap_or("");
        if path_part.is_empty() {
            if let Some(frag) = frag
                && !frag.is_empty()
                && !check_target_anchor(path, frag, anchor_cache)
            {
                bad.push(format!(
                    "{}:{}: broken same-file anchor `#{frag}`",
                    src.rel, line
                ));
            }
            continue;
        }
        let resolved = base.join(path_part);
        if !resolved.exists() {
            bad.push(format!("{}:{}: broken link `{target}`", src.rel, line));
            continue;
        }
        if let Ok(canon) = resolved.canonicalize()
            && !canon.starts_with(&canon_root)
        {
            bad.push(format!(
                "{}:{}: link `{target}` escapes repository root",
                src.rel, line
            ));
            continue;
        }
        if let Some(frag) = frag
            && !frag.is_empty()
            && !check_target_anchor(&resolved, frag, anchor_cache)
        {
            bad.push(format!(
                "{}:{}: broken anchor `#{frag}` in `{target}`",
                src.rel, line
            ));
            continue;
        }
        if resolved.extension().is_some_and(|e| e == "rs")
            && let Some(sym) = extract_symbol_label(&label)
            && !syms.check_rs_symbol(&resolved, sym)?
        {
            bad.push(format!(
                "{}:{}: linked symbol `{sym}` not defined in `{target}`",
                src.rel, line
            ));
        }
    }
    Ok(bad)
}

/// Reports bare or standalone backticked `ADR-NNNN` references in markdown documentation that
/// should be clickable relative links (`[ADR-NNNN](...)`). Skips fenced code blocks, headings,
/// existing markdown links, and self-references matching `self_adr` (e.g. `"ADR-0058"`).
pub(crate) fn unlinked_adr_refs(src: &Source, self_adr: Option<&str>) -> Vec<String> {
    let mut bad = Vec::new();
    let mut in_fence = false;
    for (idx, line) in src.lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || trimmed.starts_with('#') {
            continue;
        }
        // Scan line while skipping `[...](...)` spans and inline code spans (except standalone
        // `` `ADR-NNNN` `` which should be a clickable link).
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            // Existing markdown link `[...](...)`
            if bytes[i] == b'['
                && let Some(rel_mid) = line[i + 1..].find("](")
            {
                let after_open = i + 1 + rel_mid + 2;
                let mut depth = 1usize;
                let mut j = after_open;
                while j < bytes.len() && depth > 0 {
                    match bytes[j] {
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        _ => {}
                    }
                    if depth > 0 {
                        j += 1;
                    }
                }
                if depth == 0 {
                    i = j + 1;
                    continue;
                }
            }
            // Inline code span `` `...` ``
            if bytes[i] == b'`'
                && let Some(rel_end) = line[i + 1..].find('`')
            {
                let inner = &line[i + 1..i + 1 + rel_end];
                if is_adr_id(inner) && self_adr != Some(inner) {
                    bad.push(format!(
                        "{}:{}: unlinked `{inner}` (use `[{inner}](...)`)",
                        src.rel,
                        idx + 1
                    ));
                }
                i = i + 1 + rel_end + 1;
                continue;
            }
            // Bare `ADR-NNNN` at word boundary (ASCII byte match avoids non-ASCII boundaries)
            if bytes[i..].starts_with(b"ADR-") && i + 8 <= bytes.len() {
                let candidate = &line[i..i + 8];
                let before_ok = i == 0 || !ident_char(bytes[i - 1] as char);
                let after_ok = i + 8 == bytes.len() || !ident_char(bytes[i + 8] as char);
                if before_ok && after_ok && is_adr_id(candidate) && self_adr != Some(candidate) {
                    bad.push(format!(
                        "{}:{}: unlinked `{candidate}` (use `[{candidate}](...)`)",
                        src.rel,
                        idx + 1
                    ));
                    i += 8;
                    continue;
                }
            }
            i += 1;
        }
    }
    bad
}

fn is_adr_id(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 8 && b.starts_with(b"ADR-") && b[4..8].iter().all(u8::is_ascii_digit)
}

const SOURCE_FILE_EXTS: &[&str] = &[".rs", ".py", ".toml", ".yml", ".yaml", ".sql"];
const REPO_PATH_PREFIXES: &[&str] = &[
    "crates/", "tools/", "tests/", "scripts/", "demo/", "deploy/", "fuzz/", ".github/",
];

fn is_source_ref(inner: &str) -> bool {
    if inner.is_empty() || inner.contains([' ', '\t', '*', '<', '>', '$']) || inner.contains("::") {
        return false;
    }
    let has_ext = SOURCE_FILE_EXTS
        .iter()
        .any(|ext| inner.len() > ext.len() && inner.ends_with(ext));
    let has_prefix = REPO_PATH_PREFIXES.iter().any(|p| inner.starts_with(p))
        || (inner.starts_with("rizzdb-") && inner.contains('/'));
    has_ext || has_prefix
}

/// Reports unlinked inline-code references to repository source/config/workflow paths or bare
/// source filenames (e.g. `` `reactor.rs` ``, `` `crates/rizzdb-log/src/vfs.rs` ``,
/// `` `ci.yml` ``) in living specs under `docs/internals/`. Requiring relative Markdown links
/// (`[`reactor.rs`](../../crates/rizzdb-server/src/reactor.rs)`) lets `broken_links` verify every
/// referenced path still exists on every push.
pub(crate) fn unlinked_source_refs(src: &Source) -> Vec<String> {
    let mut bad = Vec::new();
    let mut in_fence = false;
    for (idx, line) in src.lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || trimmed.starts_with('#') {
            continue;
        }
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'['
                && let Some(rel_mid) = line[i + 1..].find("](")
            {
                let after_open = i + 1 + rel_mid + 2;
                let mut depth = 1usize;
                let mut j = after_open;
                while j < bytes.len() && depth > 0 {
                    match bytes[j] {
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        _ => {}
                    }
                    if depth > 0 {
                        j += 1;
                    }
                }
                if depth == 0 {
                    i = j + 1;
                    continue;
                }
            }
            if bytes[i] == b'`'
                && let Some(rel_end) = line[i + 1..].find('`')
            {
                let inner = &line[i + 1..i + 1 + rel_end];
                if is_source_ref(inner) {
                    bad.push(format!(
                        "{}:{}: unlinked source path `{inner}` (use a relative markdown link so existence is verified)",
                        src.rel,
                        idx + 1
                    ));
                }
                i = i + 1 + rel_end + 1;
                continue;
            }
            i += 1;
        }
    }
    bad
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_doc_leaks_catches_internals_and_allows_public_terms() {
        let src = Source::from_text(
            "docs/user/quickstart.md",
            "\
Use `rizzdb-server` or embed `rizzdb` in Rust.
Deploy to `my-app.cloud.run` with `--require-tls`.
See ADR-0058 for details.
Tracked in IS-0044 and MS-0024.
Built on rizzdb-txn and SimVfs.
Scrubs `.run` and `.seg` files.
Uses PinPolicy::read_write_limit.
",
        );
        let leaks = user_doc_leaks(&src);
        assert_eq!(leaks, BTreeSet::from([3, 4, 5, 6, 7]));
    }

    #[test]
    fn markdown_link_targets_skips_code_and_reads_references() {
        let src = Source::from_text(
            "README.md",
            "\
[Docs](docs/user/README.md#top) and [Web](https://example.com) and [Anchor](#sec).
Inline `[ignore](missing.md)` code span.
```md
[fenced](missing-fenced.md)
```
[Guides](docs/user/guides/operating.md \"Title\")
[ref-id]: docs/adr/0001-a.md#decision
",
        );
        assert_eq!(
            markdown_link_targets(&src),
            vec![
                (1, "docs/user/README.md#top".to_owned()),
                (1, "https://example.com".to_owned()),
                (1, "#sec".to_owned()),
                (6, "docs/user/guides/operating.md".to_owned()),
                (7, "docs/adr/0001-a.md#decision".to_owned()),
            ]
        );
    }

    #[test]
    fn broken_links_validates_paths_anchors_self_urls_and_file_scheme() {
        let tmp = std::env::temp_dir().join(format!("xtask_doc_links_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("docs")).unwrap();
        std::fs::create_dir_all(tmp.join("src")).unwrap();
        std::fs::write(
            tmp.join("docs/guide.md"),
            "# Guide\n\n## Setup & Options\n\n## Setup & Options\n",
        )
        .unwrap();
        std::fs::write(
            tmp.join("src/reactor.rs"),
            "pub struct Reactor;\nimpl Reactor { pub fn poll() {} }\n",
        )
        .unwrap();
        let readme = tmp.join("README.md");
        let text = "\
# Home
[ok](docs/guide.md#setup--options)
[dup-ok](docs/guide.md#setup--options-1)
[self-ok](#home)
[line-ok](docs/guide.md#L3-L5)
[`Reactor`](src/reactor.rs)
[`Reactor::poll`](src/reactor.rs)
[`reactor::Reactor`](src/reactor.rs)
[`reactor.rs`](src/reactor.rs)
[gh-ok](https://github.com/rizzhq/rizzdb/blob/main/docs/guide.md#setup--options)
[gh-tree-ok](https://github.com/rizzhq/rizzdb/tree/main/docs)
[bad-path](docs/missing.md)
[bad-anchor](docs/guide.md#nope)
[bad-rs-anchor](src/reactor.rs#Reactor)
[`MissingSym`](src/reactor.rs)
[bad-self](#nope)
[bad-file](file:///tmp/x.md)
[bad-gh-blob](https://github.com/rizzhq/rizzdb/blob/main/docs)
[bad-gh-anchor](https://github.com/rizzhq/rizzdb/blob/main/docs/guide.md#nope)
";
        std::fs::write(&readme, text).unwrap();
        let src = Source::from_text("README.md", text);
        let mut cache = std::collections::HashMap::new();
        let mut syms = WorkspaceSymbols::default();
        let errs = broken_links(&tmp, &readme, &src, &mut cache, &mut syms).unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(errs.len(), 8, "unexpected errs: {errs:#?}");
        assert!(errs.iter().any(|e| e.contains("docs/missing.md")));
        assert!(errs.iter().any(|e| e.contains("broken anchor `#nope`")));
        assert!(errs.iter().any(|e| e.contains("broken anchor `#Reactor`")));
        assert!(
            errs.iter()
                .any(|e| e.contains("linked symbol `MissingSym` not defined"))
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("broken same-file anchor `#nope`"))
        );
        assert!(errs.iter().any(|e| e.contains("file://")));
        assert!(
            errs.iter()
                .any(|e| e.contains("uses `blob` for a directory"))
        );
        assert!(errs.iter().any(|e| e.contains("guide.md#nope")));
    }

    #[test]
    fn unlinked_adr_refs_flags_bare_and_standalone_code_only() {
        let src = Source::from_text(
            "docs/adr/0058-dialect.md",
            "\
# ADR-0058 — Title
### 2026-12-09 — ADR-0051
Self ADR-0058 and linked [ADR-0057](0057-cat.md) and code `// ADR-0001` are fine.
```
ADR-0002
```
Bare ADR-0011 and standalone `ADR-0012` must fail.
",
        );
        let errs = unlinked_adr_refs(&src, Some("ADR-0058"));
        assert_eq!(errs.len(), 2, "unexpected errs: {errs:#?}");
        assert!(errs[0].contains("ADR-0011"));
        assert!(errs[1].contains("ADR-0012"));
    }

    #[test]
    fn unlinked_source_refs_flags_bare_filenames_and_repo_paths() {
        let src = Source::from_text(
            "docs/internals/server-and-security.md",
            "\
# Server (`reactor.rs` in heading ignored)
Linked [`reactor.rs`](../../crates/rizzdb-server/src/reactor.rs) is fine.
Templates `crates/<crate>/tests/fast/`, globs `*.rs`, commands `check-closeout.py --pre-push`,
symbols `TableStorage::Lsm`, and extensions `.rs` or `.run` are fine.
```bash
scripts/check-closeout.py
```
Bare `reactor.rs`, `crates/rizzdb-log/src/vfs.rs`, `rizzdb-core/src/json/`, `ci.yml`, `clippy.toml`,
and brace shorthand `crates/rizzdb-log/src/vfs/{batch.rs,io_uring.rs}` must fail.
",
        );
        let errs = unlinked_source_refs(&src);
        assert_eq!(errs.len(), 6, "unexpected errs: {errs:#?}");
        assert!(errs[0].contains("`reactor.rs`"));
        assert!(errs[1].contains("`crates/rizzdb-log/src/vfs.rs`"));
        assert!(errs[2].contains("`rizzdb-core/src/json/`"));
        assert!(errs[3].contains("`ci.yml`"));
        assert!(errs[4].contains("`clippy.toml`"));
        assert!(errs[5].contains("`crates/rizzdb-log/src/vfs/{batch.rs,io_uring.rs}`"));
    }
}
