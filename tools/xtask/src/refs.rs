//! References to decisions, issues and phases ([identifiers]): each names something that
//! exists, and code does not cite history more than it did on 2026-12-03.
//!
//! - `ADR NNNN` names a file `docs/adr/NNNN-*.md`;
//! - `` `#N` `` names an issue of `docs/roadmap.md`;
//! - `Phase N` names a phase spec `docs/archive/phases/phase-N-*.md` (a letter suffix may be
//!   added or dropped: Phase 25b is in the spec of Phase 25, Phase 13 in those of 13a and 13b).
//!
//! A code comment cites a decision or a rule, not the issue or phase that wrote it: the count
//! of `Phase N` and `` `#N` `` references under `crates/` and `tests/` may only fall
//! ([`HISTORY_REFS`]).
//!
//! [identifiers]: ../../../docs/development-process.md#identifiers

use std::collections::BTreeSet;
use std::path::Path;

type Res<T> = Result<T, String>;

/// The `Phase N` and `` `#N` `` references in Rust under `crates/` and `tests/` (fixtures
/// excluded). Lower it when references are removed; never raise it.
pub(crate) const HISTORY_REFS: usize = 3401;

/// A reference found on a line.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Ref {
    Adr(String),
    Issue(u32),
    Phase(String),
}

/// What a reference may name.
pub(crate) struct Known {
    adrs: BTreeSet<String>,
    issues: BTreeSet<u32>,
    phases: BTreeSet<String>,
}

impl Known {
    /// Reads the ADR files, the roadmap's issues and the archived phase specs.
    pub(crate) fn read(root: &Path) -> Res<Self> {
        let names = |dir: &str| -> Res<Vec<String>> {
            let path = root.join(dir);
            let mut out = Vec::new();
            for entry in std::fs::read_dir(&path).map_err(|e| format!("cannot list {dir}: {e}"))? {
                let entry = entry.map_err(|e| format!("cannot list {dir}: {e}"))?;
                out.push(entry.file_name().to_string_lossy().into_owned());
            }
            Ok(out)
        };
        let adrs = names("docs/adr")?
            .into_iter()
            .filter(|n| n.len() > 5 && n.as_bytes()[..4].iter().all(u8::is_ascii_digit))
            .map(|n| n[..4].to_owned())
            .collect();
        let phases = names("docs/archive/phases")?
            .into_iter()
            .filter_map(|n| {
                let rest = n.strip_prefix("phase-")?;
                Some(rest[..rest.find('-')?].to_owned())
            })
            .collect();
        let roadmap = std::fs::read_to_string(root.join("docs/roadmap.md"))
            .map_err(|e| format!("cannot read docs/roadmap.md: {e}"))?;
        let issues = roadmap
            .lines()
            .filter_map(|l| {
                let digits = l.strip_prefix("| `#")?;
                let end = digits.find('`')?;
                digits[..end].parse().ok()
            })
            .collect();
        Ok(Self::new(adrs, issues, phases))
    }

    pub(crate) fn new(
        adrs: BTreeSet<String>,
        issues: BTreeSet<u32>,
        phases: BTreeSet<String>,
    ) -> Self {
        Self {
            adrs,
            issues,
            phases,
        }
    }

    pub(crate) fn exists(&self, r: &Ref) -> bool {
        match r {
            Ref::Adr(n) => self.adrs.contains(n),
            Ref::Issue(n) => self.issues.contains(n),
            Ref::Phase(p) => {
                let base = p.trim_end_matches(|c: char| c.is_ascii_lowercase());
                self.phases.contains(p)
                    || self.phases.contains(base)
                    || self.phases.iter().any(|k| {
                        k.strip_prefix(p).is_some_and(|s| {
                            !s.is_empty() && s.chars().all(|c| c.is_ascii_lowercase())
                        })
                    })
            }
        }
    }

    pub(crate) fn summary(&self) -> String {
        format!(
            "{} ADRs, {} issues, {} phase specs",
            self.adrs.len(),
            self.issues.len(),
            self.phases.len()
        )
    }
}

fn boundary_before(line: &str, at: usize) -> bool {
    line[..at]
        .chars()
        .next_back()
        .is_none_or(|c| !c.is_alphanumeric() && c != '_')
}

/// The digits (and, with `letter`, one trailing lowercase letter) at the start of `s`, if
/// they end at a word boundary.
fn number(s: &str, letter: bool) -> Option<&str> {
    let digits = s.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let mut end = digits;
    if letter && s.as_bytes().get(end).is_some_and(u8::is_ascii_lowercase) {
        end += 1;
    }
    let next = s[end..].chars().next();
    if next.is_some_and(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    Some(&s[..end])
}

/// The references on `line`.
pub(crate) fn refs(line: &str) -> Vec<Ref> {
    let mut out = Vec::new();
    for (word, letter) in [
        ("ADRs ", false),
        ("ADR ", false),
        ("Phases ", true),
        ("Phase ", true),
    ] {
        for (at, _) in line.match_indices(word) {
            if !boundary_before(line, at) {
                continue;
            }
            if let Some(n) = number(&line[at + word.len()..], letter) {
                out.push(if letter {
                    Ref::Phase(n.to_owned())
                } else if n.len() == 4 {
                    Ref::Adr(n.to_owned())
                } else {
                    continue;
                });
            }
        }
    }
    for (at, _) in line.match_indices("`#") {
        let rest = &line[at + 2..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0
            && rest[digits..].starts_with('`')
            && let Ok(n) = rest[..digits].parse()
        {
            out.push(Ref::Issue(n));
        }
    }
    out
}

/// How many references on `line` cite history (a phase or an issue).
pub(crate) fn history_refs(line: &str) -> usize {
    refs(line)
        .iter()
        .filter(|r| matches!(r, Ref::Issue(_) | Ref::Phase(_)))
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_are_read_at_word_boundaries() {
        assert_eq!(
            refs("see ADR 0034 decision 5, Phase 25b and `#44`; ADRs 0013–0021"),
            [
                Ref::Adr("0013".into()),
                Ref::Adr("0034".into()),
                Ref::Phase("25b".into()),
                Ref::Issue(44)
            ]
        );
        assert_eq!(
            refs("Phases 67–69 (`#39`)"),
            [Ref::Phase("67".into()), Ref::Issue(39)]
        );
        // Not references: a longer word, a number glued to letters, a colour, a closure index.
        assert!(
            refs("XPhase 3, Phase 3x1, ADR 12, hex: \"#047857\", {closure#0}, `#a`").is_empty()
        );
        assert_eq!(history_refs("Phase 61 (`#36`) per ADR 0029"), 2);
    }

    #[test]
    fn phases_match_with_or_without_a_letter() {
        let known = Known::new(
            ["0034".into()].into(),
            [44].into(),
            ["25".into(), "13a".into(), "13b".into(), "7".into()].into(),
        );
        for (r, ok) in [
            (Ref::Phase("25b".into()), true),
            (Ref::Phase("13".into()), true),
            (Ref::Phase("7".into()), true),
            (Ref::Phase("72".into()), false),
            (Ref::Phase("1".into()), false),
            (Ref::Adr("0034".into()), true),
            (Ref::Adr("0099".into()), false),
            (Ref::Issue(44), true),
            (Ref::Issue(4), false),
        ] {
            assert_eq!(known.exists(&r), ok, "{r:?}");
        }
    }
}
