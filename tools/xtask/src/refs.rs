//! References to milestones, decisions, issues and phases ([identifiers]): each names something that
//! exists, each is written in its one form, and Rust code does not cite issues or phases.
//!
//! - `MS-NNNN` names a file `docs/records/milestones/NNNN-*.md`;
//! - `ADR-NNNN` names a file `docs/records/adr/NNNN-*.md`;
//! - `IS-XXXX` names a file `docs/records/issues/XXXX-*.md` (4 lowercase Crockford Base32 chars for
//!   new issues, or 4 digits for historical sequential issues);
//! - `Phase N` names a phase spec `docs/records/archive/phases/phase-N-*.md` (a letter suffix may be
//!   added or dropped: Phase 25b is in the spec of Phase 25, Phase 13 in those of 13a and 13b);
//! - the old forms `ADR 0034`, `ISS-0045`, and `` `#45` `` are refused.
//!
//! A code comment cites a decision or a rule, not the issue or phase that wrote it: `Phase N`
//! and `IS-XXXX` references are disallowed in Rust under `crates/` and `tests/`.
//!
//! [identifiers]: ../../../docs/project/development-process.md#identifiers

use std::collections::BTreeSet;
use std::path::Path;

type Res<T> = Result<T, String>;

/// A reference found on a line.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Ref {
    Milestone(String),
    Adr(String),
    Issue(String),
    Phase(String),
    /// `ADR 0034` or `ADRs 0013`: the old form of `ADR-0034`.
    OldAdr(String),
    /// `` `#45` `` or `ISS-0045`: old forms of `IS-0045`.
    OldIssue(String),
}

fn is_crockford_base32_lower(b: u8) -> bool {
    b.is_ascii_digit() || (b.is_ascii_lowercase() && !matches!(b, b'i' | b'l' | b'o' | b'u'))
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
        let prefixed = |dir: &str, valid: fn(&u8) -> bool| -> Res<BTreeSet<String>> {
            Ok(names(dir)?
                .into_iter()
                .filter(|n| {
                    n.len() > 5
                        && n.ends_with(".md")
                        && n.as_bytes()[..4].iter().all(valid)
                        && n.as_bytes()[4] == b'-'
                })
                .map(|n| n[..4].to_owned())
                .collect())
        };
        let phases = names("docs/records/archive/phases")?
            .into_iter()
            .filter_map(|n| {
                let rest = n.strip_prefix("phase-")?;
                Some(rest[..rest.find('-')?].to_owned())
            })
            .collect();
        Ok(Self::new(
            prefixed("docs/records/milestones", u8::is_ascii_digit)?,
            prefixed("docs/records/adr", u8::is_ascii_digit)?,
            prefixed("docs/records/issues", |b| is_crockford_base32_lower(*b))?,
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

/// Four lowercase Crockford Base32 characters at the start of `s`, ending at a word boundary
/// (covers both legacy 4-digit and collision-free random issue IDs).
fn issue_id(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.len() < 4 || !bytes[..4].iter().all(|&b| is_crockford_base32_lower(b)) {
        return None;
    }
    if s[4..].chars().next().is_some_and(word_char) {
        return None;
    }
    Some(&s[..4])
}

/// The references on `line`, in the order of their kinds.
pub(crate) fn refs(line: &str) -> Vec<Ref> {
    let mut out = Vec::new();
    for word in [
        "MS-", "ADR-", "IS-", "ISS-", "ADRs ", "ADR ", "Phases ", "Phase ",
    ] {
        for (at, _) in line.match_indices(word) {
            if !boundary_before(line, at) {
                continue;
            }
            let rest = &line[at + word.len()..];
            if word == "IS-" {
                if let Some(id) = issue_id(rest) {
                    out.push(Ref::Issue(id.to_owned()));
                }
                continue;
            }
            if word == "ISS-" {
                if let Some(id) = issue_id(rest) {
                    out.push(Ref::OldIssue(id.to_owned()));
                }
                continue;
            }
            let Some(n) = number(rest, word.starts_with("Phase")) else {
                continue;
            };
            let n = n.to_owned();
            out.push(match word {
                "MS-" if n.len() == 4 => Ref::Milestone(n),
                "ADR-" if n.len() == 4 => Ref::Adr(n),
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
            refs(
                "see ADR-0034 decision 5, Phase 25b, IS-0044 and IS-4k9m (MS-0006); ADR-0013–ADR-0021"
            ),
            [
                Ref::Milestone("0006".into()),
                Ref::Adr("0034".into()),
                Ref::Adr("0013".into()),
                Ref::Adr("0021".into()),
                Ref::Issue("0044".into()),
                Ref::Issue("4k9m".into()),
                Ref::Phase("25b".into()),
            ]
        );
        assert_eq!(
            refs("Phases 67–69 (`#39`), ISS-0044, ADRs 0013 and ADR 0021"),
            [
                Ref::OldIssue("0044".into()),
                Ref::OldAdr("0013".into()),
                Ref::OldAdr("0021".into()),
                Ref::Phase("67".into()),
                Ref::OldIssue("39".into())
            ]
        );
        // Not references: a longer word, a number glued to letters, other digit counts,
        // non-Crockford letters (i/l/o/u), uppercase placeholders, a colour, a closure index.
        assert!(
            refs(
                "XPhase 3, Phase 3x1, ADR-12, IS-00451, IS-4k9m1, IS-ilou, IS-4K9M, IS-XXXX, ISS-XXXX, XADR-0001, XIS-4k9m, RMS-0001, MS-1, hex: \"#047857\", {closure#0}, `#a`, ADR-NNNN"
            )
            .is_empty()
        );
        assert_eq!(history_refs("Phase 61 (IS-0036, IS-4k9m) per ADR-0029"), 3);
    }

    #[test]
    fn references_name_what_exists_in_their_form() {
        let known = Known::new(
            ["0006".into()].into(),
            ["0034".into()].into(),
            ["0044".into(), "4k9m".into()].into(),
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
            (Ref::Issue("4k9m".into()), true),
            (Ref::Issue("0004".into()), false),
            (Ref::Issue("zzzz".into()), false),
            (Ref::OldAdr("0034".into()), false),
            (Ref::OldIssue("44".into()), false),
        ] {
            assert_eq!(known.exists(&r), ok, "{r:?}");
        }
    }
}
