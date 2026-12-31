//! References to Architecture Decision Records (`ADR-NNNN`): each `ADR-NNNN` names a file
//! `docs/adr/NNNN-*.md`, and legacy or internal planning identifiers (`MS-NNNN`, `IS-XXXX`,
//! `ISS-XXXX`, `Phase N`, `` `#N` ``, `ADR NNNN`) are refused across both source code and docs.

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
    /// `` `#45` `` or `ISS-0045`: old forms of issue identifiers.
    OldIssue(String),
}

fn is_crockford_base32_lower(b: u8) -> bool {
    b.is_ascii_digit() || (b.is_ascii_lowercase() && !matches!(b, b'i' | b'l' | b'o' | b'u'))
}

/// Known ADR numbers under `docs/adr/`, including which ones are `Status: superseded`.
pub(crate) struct Known {
    adrs: BTreeSet<String>,
    superseded: BTreeSet<String>,
}

impl Known {
    /// Reads the ADR files in `docs/adr/` and records which ADRs are `superseded`.
    pub(crate) fn read(root: &Path) -> Res<Self> {
        let dir = "docs/adr";
        let path = root.join(dir);
        let mut adrs = BTreeSet::new();
        let mut superseded = BTreeSet::new();
        for entry in std::fs::read_dir(&path).map_err(|e| format!("cannot list {dir}: {e}"))? {
            let entry = entry.map_err(|e| format!("cannot list {dir}: {e}"))?;
            let n = entry.file_name().to_string_lossy().into_owned();
            if n.len() > 5
                && n.ends_with(".md")
                && n.as_bytes()[..4].iter().all(u8::is_ascii_digit)
                && n.as_bytes()[4] == b'-'
            {
                let num = n[..4].to_owned();
                let text = std::fs::read_to_string(entry.path())
                    .map_err(|e| format!("cannot read {dir}/{n}: {e}"))?;
                let is_sup = text
                    .lines()
                    .take_while(|l| !l.starts_with("## "))
                    .any(|l| l.trim() == "- **Status:** superseded");
                if is_sup {
                    superseded.insert(num.clone());
                }
                adrs.insert(num);
            }
        }
        Ok(Self::with_superseded(adrs, superseded))
    }

    #[cfg(test)]
    pub(crate) fn new(adrs: BTreeSet<String>) -> Self {
        Self::with_superseded(adrs, BTreeSet::new())
    }

    pub(crate) fn with_superseded(adrs: BTreeSet<String>, superseded: BTreeSet<String>) -> Self {
        Self { adrs, superseded }
    }

    /// Whether `r` names an existing ADR in its canonical `ADR-NNNN` form (any status).
    pub(crate) fn exists(&self, r: &Ref) -> bool {
        match r {
            Ref::Adr(n) => self.adrs.contains(n),
            Ref::Milestone(_)
            | Ref::Issue(_)
            | Ref::Phase(_)
            | Ref::OldAdr(_)
            | Ref::OldIssue(_) => false,
        }
    }

    /// Whether `r` names an existing non-`superseded` ADR in its canonical `ADR-NNNN` form.
    pub(crate) fn exists_active(&self, r: &Ref) -> bool {
        match r {
            Ref::Adr(n) => self.adrs.contains(n) && !self.superseded.contains(n),
            Ref::Milestone(_)
            | Ref::Issue(_)
            | Ref::Phase(_)
            | Ref::OldAdr(_)
            | Ref::OldIssue(_) => false,
        }
    }

    pub(crate) fn summary(&self) -> String {
        format!(
            "{} ADRs ({} superseded)",
            self.adrs.len(),
            self.superseded.len()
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

/// Four lowercase Crockford Base32 characters at the start of `s`, ending at a word boundary.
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
        "MS-", "EP-", "ADR-", "IS-", "TK-", "ISS-", "ADRs ", "ADR ", "Phases ", "Phase ",
    ] {
        for (at, _) in line.match_indices(word) {
            if !boundary_before(line, at) {
                continue;
            }
            let rest = &line[at + word.len()..];
            if word == "IS-" || word == "TK-" {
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
                "MS-" | "EP-" if n.len() == 4 => Ref::Milestone(n),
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

/// How many references on `line` cite history or internal planning IDs (milestone, phase, or issue).
pub(crate) fn history_refs(line: &str) -> usize {
    refs(line)
        .iter()
        .filter(|r| {
            matches!(
                r,
                Ref::Milestone(_) | Ref::Issue(_) | Ref::Phase(_) | Ref::OldIssue(_)
            )
        })
        .count()
}

/// References split across a line wrap where `prev` ends with a reference prefix (`ADR`, `ADRs`,
/// `ADR-`, `Phase`, `Phases`, `MS-`, `EP-`, `IS-`, `TK-`, `ISS-`) and `next` begins with the
/// identifier (after optional indentation or comment markers).
pub(crate) fn cross_line_refs(prev: &str, next: &str) -> Vec<Ref> {
    let pt = prev.trim_end();
    let matched_kw = [
        "ADRs", "ADR-", "ADR", "Phases", "Phase", "ISS-", "MS-", "EP-", "IS-", "TK-",
    ]
    .into_iter()
    .find(|&kw| pt.ends_with(kw) && boundary_before(pt, pt.len() - kw.len()));
    let Some(kw) = matched_kw else {
        return Vec::new();
    };
    let nt = next
        .trim_start_matches([' ', '\t'])
        .trim_start_matches(['/', '!', '*', '#'])
        .trim_start_matches([' ', '\t']);
    if nt.is_empty() {
        return Vec::new();
    }
    let sep = if kw.ends_with('-') { "" } else { " " };
    let head: String = nt.chars().take(16).collect();
    let synthetic = format!("{kw}{sep}{head}");
    refs(&synthetic)
}

/// How many cross-line references between `prev` and `next` cite history or internal planning IDs.
pub(crate) fn cross_line_history_refs(prev: &str, next: &str) -> usize {
    cross_line_refs(prev, next)
        .iter()
        .filter(|r| {
            matches!(
                r,
                Ref::Milestone(_) | Ref::Issue(_) | Ref::Phase(_) | Ref::OldIssue(_)
            )
        })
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
        assert!(
            refs(
                "XPhase 3, Phase 3x1, ADR-12, IS-00451, IS-4k9m1, IS-ilou, IS-4K9M, IS-XXXX, ISS-XXXX, XADR-0001, XIS-4k9m, RMS-0001, MS-1, hex: \"#047857\", {closure#0}, `#a`, ADR-NNNN"
            )
            .is_empty()
        );
        assert_eq!(
            history_refs("Phase 61 (IS-0036, IS-4k9m, MS-0006, TK-4k9m, EP-0058) per ADR-0029"),
            6
        );
    }

    #[test]
    fn cross_line_references_are_caught_across_newlines() {
        assert_eq!(
            cross_line_refs("was removed in Phase", "19 by decision"),
            [Ref::Phase("19".into())]
        );
        assert_eq!(
            cross_line_history_refs("/// removed in Phase", "/// 19 by decision"),
            1
        );
        assert_eq!(
            cross_line_refs("replaced by [ADR", "0037](0037-change-driven.md)"),
            [Ref::OldAdr("0037".into())]
        );
        assert_eq!(
            cross_line_refs("see ADR-", "  0001 for details"),
            [Ref::Adr("0001".into())]
        );
        assert!(cross_line_refs("the ADR", "hold rule applies").is_empty());
    }

    #[test]
    fn references_allow_only_existing_adrs() {
        let known = Known::new(["0034".into()].into());
        for (r, ok) in [
            (Ref::Adr("0034".into()), true),
            (Ref::Adr("0099".into()), false),
            (Ref::Phase("25b".into()), false),
            (Ref::Milestone("0006".into()), false),
            (Ref::Issue("0044".into()), false),
            (Ref::Issue("4k9m".into()), false),
            (Ref::OldAdr("0034".into()), false),
            (Ref::OldIssue("44".into()), false),
        ] {
            assert_eq!(known.exists(&r), ok, "{r:?}");
        }
    }
}
