//! Documentation hygiene rules for `cargo xtask check-disallowed`:
//!
//! 1. User-facing documentation (`README.md`, `CONTRIBUTING.md`, `SECURITY.md`, `CHANGELOG.md`,
//!    `docs/user/**/*.md`) must stay free of internal engineering jargon, record/history IDs
//!    (`ADR-NNNN`, `MS-NNNN`, `IS-XXXX`, `ISS-XXXX`, `Phase N`), internal workspace crate names,
//!    and internal on-disk file extensions.
//! 2. Local relative markdown links in living docs (`README.md`, `CONTRIBUTING.md`, `SECURITY.md`,
//!    `CHANGELOG.md`, `docs/**/*.md`) must point to existing paths inside the repository.

use super::{Source, has_word};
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

/// Extracts local relative markdown link targets `(line_1based, raw_target)` from `src`, skipping
/// fenced code blocks and inline code spans.
pub(crate) fn local_link_targets(src: &Source) -> Vec<(usize, String)> {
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
        let bytes = line.as_bytes();
        let mut i = 0;
        let mut in_code = false;
        while i < bytes.len() {
            if bytes[i] == b'`' {
                in_code = !in_code;
                i += 1;
                continue;
            }
            if !in_code && bytes[i] == b']' && bytes.get(i + 1) == Some(&b'(') {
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
                    let raw = line[start..j].trim();
                    let target = raw
                        .strip_prefix('<')
                        .and_then(|s| s.split_once('>').map(|(a, _)| a))
                        .unwrap_or_else(|| raw.split_whitespace().next().unwrap_or(""));
                    if !target.is_empty()
                        && !target.starts_with('#')
                        && !target.starts_with("http://")
                        && !target.starts_with("https://")
                        && !target.starts_with("mailto:")
                    {
                        let path_part = target
                            .split('#')
                            .next()
                            .unwrap_or("")
                            .split('?')
                            .next()
                            .unwrap_or("");
                        if !path_part.is_empty() {
                            out.push((idx + 1, path_part.to_owned()));
                        }
                    }
                    i = j + 1;
                    continue;
                }
            }
            i += 1;
        }
    }
    out
}

/// Reports broken or repo-escaping local markdown links in `path`.
pub(crate) fn broken_links(root: &Path, path: &Path, src: &Source) -> Vec<String> {
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    let canon_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut bad = Vec::new();
    for (line, target) in local_link_targets(src) {
        let resolved = base.join(&target);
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
    fn local_link_targets_skips_code_and_external_urls() {
        let src = Source::from_text(
            "README.md",
            "\
[Docs](docs/user/README.md#top) and [Web](https://example.com) and [Anchor](#sec).
Inline `[ignore](missing.md)` code span.
```md
[fenced](missing-fenced.md)
```
[Guides](docs/user/guides/operating.md \"Title\")
",
        );
        assert_eq!(
            local_link_targets(&src),
            vec![
                (1, "docs/user/README.md".to_owned()),
                (6, "docs/user/guides/operating.md".to_owned()),
            ]
        );
    }
}
