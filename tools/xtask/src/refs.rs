//! References to milestones, decisions, issues and phases ([identifiers]): each names something that
//! exists, each is written in its one form, and code does not cite history more than it did
//! on 2026-12-03.
//!
//! - `MS-NNNN` names a file `docs/milestones/NNNN-*.md`;
//! - `ADR-NNNN` names a file `docs/adr/NNNN-*.md`;
//! - `ISS-NNNN` names a file `docs/issues/NNNN-*.md`;
//! - `Phase N` names a phase spec `docs/archive/phases/phase-N-*.md` (a letter suffix may be
//!   added or dropped: Phase 25b is in the spec of Phase 25, Phase 13 in those of 13a and 13b);
//! - the old forms `ADR 0034` and `` `#45` `` are refused.
//!
//! A code comment cites a decision or a rule, not the issue or phase that wrote it: the count
//! of `Phase N` and `ISS-NNNN` references under `crates/` and `tests/` may only fall
//! ([`HISTORY_REFS`]).
//!
//! [identifiers]: ../../../docs/development-process.md#identifiers

use std::collections::BTreeSet;
use std::path::Path;

type Res<T> = Result<T, String>;

/// The `Phase N` and `ISS-NNNN` references in Rust under `crates/` and `tests/` (fixtures
/// excluded). Lower it when references are removed; never raise it.
pub(crate) const HISTORY_REFS: usize = 3365;

/// A reference found on a line.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Ref {
    Milestone(String),
    Adr(String),
    Issue(String),
    Phase(String),
    /// `ADR 0034` or `ADRs 0013`: the old form of `ADR-0034`.
    OldAdr(String),
    /// `` `#45` ``: the old form of `ISS-0045`.
    OldIssue(String),
}

/// What a reference may name.
pub(crate) struct Known {
    milestones: BTreeSet<String>,
    adrs: BTreeSet<String>,
    issues: BTreeSet<String>,
    phases: BTreeSet<String>,
}

impl Known {
    /// Reads the milestone, ADR and issue files and the archived phase specs.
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
        let numbered = |dir: &str| -> Res<BTreeSet<String>> {
            Ok(names(dir)?
                .into_iter()
                .filter(|n| {
                    n.len() > 5
                        && n.as_bytes()[..4].iter().all(u8::is_ascii_digit)
                        && n.as_bytes()[4] == b'-'
                })
                .map(|n| n[..4].to_owned())
                .collect())
        };
        let phases = names("docs/archive/phases")?
            .into_iter()
            .filter_map(|n| {
                let rest = n.strip_prefix("phase-")?;
                Some(rest[..rest.find('-')?].to_owned())
            })
            .collect();
        Ok(Self::new(
            numbered("docs/milestones")?,
            numbered("docs/adr")?,
            numbered("docs/issues")?,
            phases,
        ))
    }

    pub(crate) fn new(
        milestones: BTreeSet<String>,
        adrs: BTreeSet<String>,
        issues: BTreeSet<String>,
        phases: BTreeSet<String>,
    ) -> Self {
        Self {
            milestones,
            adrs,
            issues,
            phases,
        }
    }

    /// Whether `r` names something that exists in its one form.
    pub(crate) fn exists(&self, r: &Ref) -> bool {
        match r {
            Ref::Milestone(n) => self.milestones.contains(n),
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
            Ref::OldAdr(_) | Ref::OldIssue(_) => false,
        }
    }

    pub(crate) fn summary(&self) -> String {
        format!(
            "{} milestones, {} ADRs, {} issues, {} phase specs",
            self.milestones.len(),
            self.adrs.len(),
            self.issues.len(),
            self.phases.len()
        )
    }
}

fn word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn boundary_before(line: &str, at: usize) -> bool {
    line[..at].chars().next_back().is_none_or(|c| !word_char(c))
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
    if s[end..].chars().next().is_some_and(word_char) {
        return None;
    }
    Some(&s[..end])
}

/// The references on `line`, in the order of their kinds.
pub(crate) fn refs(line: &str) -> Vec<Ref> {
    let mut out = Vec::new();
    for word in ["MS-", "ADR-", "ISS-", "ADRs ", "ADR ", "Phases ", "Phase "] {
        for (at, _) in line.match_indices(word) {
            if !boundary_before(line, at) {
                continue;
            }
            let Some(n) = number(&line[at + word.len()..], word.starts_with("Phase")) else {
                continue;
            };
            let n = n.to_owned();
            out.push(match word {
                "MS-" if n.len() == 4 => Ref::Milestone(n),
                "ADR-" if n.len() == 4 => Ref::Adr(n),
                "ISS-" if n.len() == 4 => Ref::Issue(n),
                "ADRs " | "ADR " if n.len() == 4 => Ref::OldAdr(n),
                "Phases " | "Phase " => Ref::Phase(n),
                _ => continue,
            });
        }
    }
    for (at, _) in line.match_indices("`#") {
        let rest = &line[at + 2..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 && rest[digits..].starts_with('`') {
            out.push(Ref::OldIssue(rest[..digits].to_owned()));
        }
    }
    out
}

/// How many references on `line` cite history (a phase or an issue).
pub(crate) fn history_refs(line: &str) -> usize {
    refs(line)
        .iter()
        .filter(|r| matches!(r, Ref::Issue(_) | Ref::Phase(_) | Ref::OldIssue(_)))
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_are_read_at_word_boundaries() {
        assert_eq!(
            refs("see ADR-0034 decision 5, Phase 25b and ISS-0044 (MS-0006); ADR-0013–ADR-0021"),
            [
                Ref::Milestone("0006".into()),
                Ref::Adr("0034".into()),
                Ref::Adr("0013".into()),
                Ref::Adr("0021".into()),
                Ref::Issue("0044".into()),
                Ref::Phase("25b".into()),
            ]
        );
        assert_eq!(
            refs("Phases 67–69 (`#39`), ADRs 0013 and ADR 0021"),
            [
                Ref::OldAdr("0013".into()),
                Ref::OldAdr("0021".into()),
                Ref::Phase("67".into()),
                Ref::OldIssue("39".into())
            ]
        );
        // Not references: a longer word, a number glued to letters, other digit counts, a
        // colour, a closure index, a placeholder.
        assert!(
            refs(
                "XPhase 3, Phase 3x1, ADR-12, ISS-00451, XADR-0001, RMS-0001, MS-1, hex: \"#047857\", {closure#0}, `#a`, ADR-NNNN"
            )
            .is_empty()
        );
        assert_eq!(history_refs("Phase 61 (ISS-0036) per ADR-0029"), 2);
    }

    #[test]
    fn references_name_what_exists_in_their_form() {
        let known = Known::new(
            ["0006".into()].into(),
            ["0034".into()].into(),
            ["0044".into()].into(),
            ["25".into(), "13a".into(), "13b".into(), "7".into()].into(),
        );
        for (r, ok) in [
            (Ref::Phase("25b".into()), true),
            (Ref::Phase("13".into()), true),
            (Ref::Phase("7".into()), true),
            (Ref::Phase("72".into()), false),
            (Ref::Phase("1".into()), false),
            (Ref::Milestone("0006".into()), true),
            (Ref::Milestone("0012".into()), false),
            (Ref::Adr("0034".into()), true),
            (Ref::Adr("0099".into()), false),
            (Ref::Issue("0044".into()), true),
            (Ref::Issue("0004".into()), false),
            (Ref::OldAdr("0034".into()), false),
            (Ref::OldIssue("44".into()), false),
        ] {
            assert_eq!(known.exists(&r), ok, "{r:?}");
        }
    }
}
