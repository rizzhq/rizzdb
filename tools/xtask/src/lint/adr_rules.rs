//! Strict schema, bidirectional lineage symmetry, and `## Amendments` consistency rules for
//! Architecture Decision Records (`docs/adr/NNNN-<slug>.md`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::Res;

/// Canonical ADR metadata header keys in required order.
const HEADER_KEYS: &[&str] = &[
    "Status",
    "Created",
    "Supersedes",
    "Superseded by",
    "Amends",
    "Amended by",
    "Related",
];

/// Hard line-count cap for new ADRs (`ADR-0137+`) so each file stays a concise single decision
/// while evolving mechanics live in `docs/internals/`.
const MAX_NEW_ADR_LINES: usize = 80;
/// Hard line-count cap for existing ADRs (`<= ADR-0136`).
const MAX_LEGACY_ADR_LINES: usize = 100;
const LEGACY_ADR_CUTOFF: &str = "0136";
/// Maximum non-empty prose lines under each `### YYYY-MM-DD — [ADR-NNNN](...)` pointer.
const MAX_AMENDMENT_ENTRY_LINES: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AdrLink {
    pub(crate) num: String,
    pub(crate) target: String,
}

#[derive(Debug)]
pub(crate) struct AdrFile {
    pub(crate) rel: String,
    pub(crate) file_name: String,
    pub(crate) num: String,
    pub(crate) status: String,
    pub(crate) supersedes: Vec<AdrLink>,
    pub(crate) superseded_by: Vec<AdrLink>,
    pub(crate) amends: Vec<AdrLink>,
    pub(crate) amended_by: Vec<AdrLink>,
    pub(crate) related: Vec<AdrLink>,
    pub(crate) has_amendments_section: bool,
    pub(crate) amendment_heading_links: Vec<AdrLink>,
    pub(crate) amendment_adr_mentions: BTreeSet<String>,
}

fn is_four_digits(s: &str) -> bool {
    s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_iso_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
}

fn is_valid_adr_slug_filename(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".md") else {
        return false;
    };
    if stem.len() < 6 || !is_four_digits(&stem[..4]) || stem.as_bytes()[4] != b'-' {
        return false;
    }
    let slug = &stem[5..];
    !slug.starts_with('-')
        && !slug.ends_with('-')
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Parses a non-empty comma-separated list of `[ADR-NNNN](NNNN-<slug>.md)` links, enforcing
/// strictly ascending ADR numbers and rejecting self-references.
fn parse_adr_link_list(
    rel: &str,
    field_label: &str,
    self_num: &str,
    raw: &str,
    errors: &mut Vec<String>,
) -> Vec<AdrLink> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        errors.push(format!(
            "{rel}: `{field_label}` must not be empty (omit the line when unused)"
        ));
        return Vec::new();
    }
    let mut out: Vec<AdrLink> = Vec::new();
    for part in trimmed.split(',') {
        let item = part.trim();
        let parsed = (|| -> Option<AdrLink> {
            let rest = item.strip_prefix("[ADR-")?;
            let (num, tail) = rest.split_once("](")?;
            let target = tail.strip_suffix(')')?;
            if !is_four_digits(num) || !is_valid_adr_slug_filename(target) || &target[..4] != num {
                return None;
            }
            Some(AdrLink {
                num: num.to_owned(),
                target: target.to_owned(),
            })
        })();
        let Some(link) = parsed else {
            errors.push(format!(
                "{rel}: `{field_label}` item `{item}` must be a clean relative link `[ADR-NNNN](NNNN-<slug>.md)`"
            ));
            continue;
        };
        if link.num == self_num {
            errors.push(format!(
                "{rel}: `{field_label}` must not reference itself (ADR-{self_num})"
            ));
            continue;
        }
        if let Some(prev) = out.last()
            && prev.num >= link.num
        {
            errors.push(format!(
                "{rel}: `{field_label}` links must be strictly ascending without duplicates (saw ADR-{} after ADR-{})",
                link.num, prev.num
            ));
            continue;
        }
        out.push(link);
    }
    out
}

/// Case-insensitive phrases that leak project timelines, milestones, phases, or internal planning
/// artifacts into public ADRs (checked at ASCII word boundaries on non-fenced lines).
const DISALLOWED_PLANNING_PHRASES: &[&str] = &[
    "milestone",
    "milestones",
    "epic",
    "epics",
    "sprint",
    "sprints",
    "roadmap",
    "roadmaps",
    "decision log",
    "decision-log",
    "phase spec",
    "phase-spec",
    "phase log",
    "phase-log",
    "phase plan",
    "phase-plan",
    "first phase",
    "later phase",
    "next phase",
    "earlier phase",
    "earlier phases",
    "this phase",
    "when a phase",
    "the phase",
    "each phase",
    "phase's",
    "exit criterion",
    "exit criteria",
    "work item",
    "work-item",
    "joint-review item",
    "an earlier revision",
];

fn is_ascii_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn find_disallowed_planning_marker(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    // 1. Case-sensitive milestone / phase / internal-RFC codes (`P0`..`P9`, `M0`..`M9`, `RFC 0xxx`).
    let mut i = 0;
    while i < bytes.len() {
        if is_ascii_word_byte(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_ascii_word_byte(bytes[i]) {
                i += 1;
            }
            let tok = &bytes[start..i];
            if tok.len() == 2 && matches!(tok[0], b'P' | b'M') && tok[1].is_ascii_digit() {
                return Some(line[start..i].to_owned());
            }
            if tok == b"RFC"
                && bytes.get(i) == Some(&b' ')
                && bytes.get(i + 1) == Some(&b'0')
                && bytes.get(i + 2).is_some_and(u8::is_ascii_digit)
            {
                let mut end = i + 2;
                while end < bytes.len() && bytes[end].is_ascii_digit() {
                    end += 1;
                }
                return Some(line[start..end].to_owned());
            }
        } else {
            i += 1;
        }
    }

    // 2. Case-insensitive project-planning phrases and `p<N>-plan`/`pre`/`post` markers.
    let lower = line.to_ascii_lowercase();
    let lb = lower.as_bytes();
    for &phrase in DISALLOWED_PLANNING_PHRASES {
        for (at, _) in lower.match_indices(phrase) {
            let before_ok = at == 0 || !is_ascii_word_byte(lb[at - 1]);
            let end = at + phrase.len();
            let after_ok = end == lb.len() || !is_ascii_word_byte(lb[end]);
            if before_ok && after_ok {
                return Some(phrase.to_owned());
            }
        }
    }
    for (at, _) in lower.match_indices("docs/p") {
        if (at == 0 || !is_ascii_word_byte(lb[at - 1]))
            && lb.get(at + 6).is_some_and(u8::is_ascii_digit)
        {
            return Some(lower[at..at + 7].to_owned());
        }
    }
    let mut j = 0;
    while j < lb.len() {
        if lb[j] == b'p' && (j == 0 || !is_ascii_word_byte(lb[j - 1])) {
            let digits = lb[j + 1..]
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .count();
            if (1..=2).contains(&digits) && lb.get(j + 1 + digits) == Some(&b'-') {
                let rest = &lower[j + 2 + digits..];
                for tag in ["plan", "pre", "post"] {
                    if rest.starts_with(tag)
                        && rest
                            .as_bytes()
                            .get(tag.len())
                            .is_none_or(|&b| !is_ascii_word_byte(b))
                    {
                        let end = j + 2 + digits + tag.len();
                        return Some(lower[j..end].to_owned());
                    }
                }
            }
        }
        j += 1;
    }
    None
}

fn check_adr_planning_markers(
    rel: &str,
    file_name: &str,
    lines: &[&str],
    errors: &mut Vec<String>,
) {
    let slug = &file_name[5..file_name.len() - 3];
    let segs: Vec<&str> = slug.split('-').collect();
    for (idx, &seg) in segs.iter().enumerate() {
        let is_pm_code = seg.len() == 2
            && matches!(seg.as_bytes()[0], b'p' | b'm')
            && seg.as_bytes()[1].is_ascii_digit();
        let is_plan_noun = matches!(
            seg,
            "milestone"
                | "milestones"
                | "epic"
                | "epics"
                | "sprint"
                | "sprints"
                | "roadmap"
                | "roadmaps"
        );
        let is_plan_phase = matches!(seg, "phase" | "phases")
            && !(idx > 0 && matches!(segs[idx - 1], "two" | "2" | "three" | "3" | "multi"));
        if is_pm_code || is_plan_noun || is_plan_phase {
            errors.push(format!(
                "{rel}: ADR file slug `{file_name}` contains disallowed milestone/phase marker `{seg}`"
            ));
        }
    }

    let mut in_fence = false;
    let mut prev_prose: Option<&str> = None;
    for (idx, &line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            prev_prose = None;
            continue;
        }
        if in_fence {
            continue;
        }
        if let Some(marker) = find_disallowed_planning_marker(line) {
            errors.push(format!(
                "{rel}:{}: ADR contains disallowed milestone/planning marker `{marker}`",
                idx + 1
            ));
        } else if let Some(prev) = prev_prose
            && !prev.trim().is_empty()
            && !trimmed.is_empty()
        {
            let tail: String = prev
                .trim_end()
                .chars()
                .rev()
                .take(24)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let head: String = trimmed.chars().take(24).collect();
            let joined = format!("{tail} {head}");
            if find_disallowed_planning_marker(&tail).is_none()
                && find_disallowed_planning_marker(&head).is_none()
                && let Some(marker) = find_disallowed_planning_marker(&joined)
            {
                errors.push(format!(
                    "{rel}:{}: ADR contains line-wrapped milestone/planning marker `{marker}`",
                    idx + 1
                ));
            }
        }
        prev_prose = Some(line);
    }
}

fn collect_adr_mentions(line: &str, out: &mut BTreeSet<String>) {
    for r in crate::refs::refs(line) {
        if let crate::refs::Ref::Adr(n) = r {
            out.insert(n);
        }
    }
}

/// Parses and validates a single ADR markdown document (`rel` is used in error messages;
/// `file_name` is the basename `NNNN-<slug>.md`).
pub(crate) fn parse_adr(
    rel: &str,
    file_name: &str,
    text: &str,
    errors: &mut Vec<String>,
) -> Option<AdrFile> {
    if !is_valid_adr_slug_filename(file_name) {
        errors.push(format!(
            "{rel}: ADR file name `{file_name}` must match `NNNN-<lowercase-slug>.md`"
        ));
        return None;
    }
    let num = file_name[..4].to_owned();
    if text.starts_with("---\n") {
        errors.push(format!(
            "{rel}: ADR must use Markdown metadata header, not YAML front matter"
        ));
        return None;
    }

    let mut cur_line = 1usize;
    for &b in text.as_bytes() {
        if b == b'\n' {
            cur_line += 1;
        } else if b < 0x20 || b == 0x7f {
            errors.push(format!(
                "{rel}:{cur_line}: ADR contains raw ASCII control byte 0x{b:02x} (escape magic bytes as `\\0` / `\\xNN` so Markdown renders cleanly)"
            ));
            break;
        }
    }

    let lines: Vec<&str> = text.lines().collect();
    let max_lines = if num.as_str() <= LEGACY_ADR_CUTOFF {
        MAX_LEGACY_ADR_LINES
    } else {
        MAX_NEW_ADR_LINES
    };
    if lines.len() > max_lines {
        errors.push(format!(
            "{rel}: {} lines exceeds ADR cap of {max_lines} lines (keep ADRs concise and move evolving subsystem mechanics to docs/internals/)",
            lines.len()
        ));
    }
    let first = lines.first().copied().unwrap_or("");
    let expected_h1 = format!("# ADR-{num} — ");
    let Some(title) = first.strip_prefix(&expected_h1) else {
        errors.push(format!(
            "{rel}: first line must start with `{expected_h1}<title>`"
        ));
        return None;
    };
    if title.trim().is_empty() {
        errors.push(format!("{rel}: empty ADR title in H1 heading"));
    }
    check_adr_planning_markers(rel, file_name, &lines, errors);

    // Parse metadata header block before the first `## ` heading.
    let first_h2 = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, l)| l.starts_with("## "))
        .map(|(idx, _)| idx)
        .unwrap_or(lines.len());

    let mut raw_entries: Vec<(String, String)> = Vec::new();
    let mut started_meta = false;
    let mut ended_meta = false;
    for &line in &lines[1..first_h2] {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if started_meta {
                ended_meta = true;
            }
            continue;
        }
        if ended_meta {
            errors.push(format!(
                "{rel}: unexpected content `{trimmed}` between metadata header and first `## ` section"
            ));
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("- **") {
            let Some((key, raw_val)) = rest.split_once(":**") else {
                errors.push(format!(
                    "{rel}: malformed metadata bullet `{trimmed}` (expected `- **Key:** value`)"
                ));
                continue;
            };
            started_meta = true;
            raw_entries.push((key.trim().to_owned(), raw_val.trim().to_owned()));
        } else if started_meta && line.starts_with("  ") {
            if let Some(last) = raw_entries.last_mut() {
                if !last.1.is_empty() {
                    last.1.push(' ');
                }
                last.1.push_str(trimmed);
            }
        } else {
            errors.push(format!(
                "{rel}: unexpected line `{trimmed}` in ADR header before first `## ` section"
            ));
            break;
        }
    }

    let mut status_val: Option<String> = None;
    let mut has_created = false;
    let mut supersedes = Vec::new();
    let mut superseded_by = Vec::new();
    let mut amends = Vec::new();
    let mut amended_by = Vec::new();
    let mut related = Vec::new();
    let mut prev_order: Option<usize> = None;

    for (key, val) in &raw_entries {
        let Some(order) = HEADER_KEYS.iter().position(|&k| k == key) else {
            errors.push(format!(
                "{rel}: unknown ADR header key `{key}` (allowed in order: {})",
                HEADER_KEYS.join(", ")
            ));
            continue;
        };
        if let Some(prev) = prev_order
            && order <= prev
        {
            errors.push(format!(
                "{rel}: ADR header key `{key}` is duplicated or out of canonical order ({})",
                HEADER_KEYS.join(" -> ")
            ));
        }
        prev_order = Some(order);

        match key.as_str() {
            "Status" => {
                if !matches!(val.as_str(), "proposed" | "accepted" | "superseded") {
                    errors.push(format!(
                        "{rel}: invalid status `{val}` (expected `proposed`, `accepted`, or `superseded`)"
                    ));
                }
                status_val = Some(val.clone());
            }
            "Created" => {
                if !is_iso_date(val) {
                    errors.push(format!(
                        "{rel}: invalid created date `{val}` (expected YYYY-MM-DD)"
                    ));
                }
                has_created = true;
            }
            "Supersedes" => {
                supersedes = parse_adr_link_list(rel, "Supersedes", &num, val, errors);
            }
            "Superseded by" => {
                superseded_by = parse_adr_link_list(rel, "Superseded by", &num, val, errors);
            }
            "Amends" => {
                amends = parse_adr_link_list(rel, "Amends", &num, val, errors);
            }
            "Amended by" => {
                amended_by = parse_adr_link_list(rel, "Amended by", &num, val, errors);
            }
            "Related" => {
                related = parse_adr_link_list(rel, "Related", &num, val, errors);
            }
            _ => unreachable!(),
        }
    }

    if status_val.is_none() || !has_created {
        errors.push(format!(
            "{rel}: header must include `- **Status:**` and `- **Created:**`"
        ));
    }
    let status = status_val.unwrap_or_default();
    if status == "superseded" && superseded_by.is_empty() {
        errors.push(format!(
            "{rel}: status is `superseded` without `- **Superseded by:**`"
        ));
    }
    if status != "superseded" && !superseded_by.is_empty() {
        errors.push(format!(
            "{rel}: `- **Superseded by:**` requires `- **Status:** superseded`"
        ));
    }
    if status == "proposed" && (!supersedes.is_empty() || !amends.is_empty()) {
        errors.push(format!(
            "{rel}: `proposed` reservation ADR must not declare `Supersedes` or `Amends` before acceptance"
        ));
    }

    // Disjointness across header link fields on the same ADR.
    let mut seen_targets: BTreeMap<String, &'static str> = BTreeMap::new();
    for (label, list) in [
        ("Supersedes", &supersedes),
        ("Superseded by", &superseded_by),
        ("Amends", &amends),
        ("Amended by", &amended_by),
        ("Related", &related),
    ] {
        for link in list {
            if let Some(prev_label) = seen_targets.insert(link.num.clone(), label) {
                errors.push(format!(
                    "{rel}: ADR-{} appears in both `{prev_label}` and `{label}`",
                    link.num
                ));
            }
        }
    }

    // Directionality on lineage fields.
    for link in &supersedes {
        if link.num >= num {
            errors.push(format!(
                "{rel}: `Supersedes` target ADR-{} must be older than ADR-{num}",
                link.num
            ));
        }
    }
    for link in &superseded_by {
        if link.num <= num {
            errors.push(format!(
                "{rel}: `Superseded by` target ADR-{} must be newer than ADR-{num}",
                link.num
            ));
        }
    }
    for link in &amends {
        if link.num >= num {
            errors.push(format!(
                "{rel}: `Amends` target ADR-{} must be older than ADR-{num}",
                link.num
            ));
        }
    }
    for link in &amended_by {
        if link.num <= num {
            errors.push(format!(
                "{rel}: `Amended by` target ADR-{} must be newer than ADR-{num}",
                link.num
            ));
        }
    }

    // Body section structure & `## Amendments` parsing (skipping fenced code blocks).
    let mut in_fence = false;
    let mut has_decision = false;
    let mut amendments_start: Option<usize> = None;
    let mut h2_sections: Vec<(usize, &str)> = Vec::new();
    for (idx, &line) in lines.iter().enumerate().skip(first_h2) {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if let Some(sec) = line.strip_prefix("## ") {
            let sec_trimmed = sec.trim();
            h2_sections.push((idx, sec_trimmed));
            if sec_trimmed == "Decision" {
                has_decision = true;
            } else if sec_trimmed == "Amendments" {
                if amendments_start.is_some() {
                    errors.push(format!("{rel}: duplicate `## Amendments` section"));
                } else {
                    amendments_start = Some(idx);
                }
            } else if sec_trimmed.starts_with("Amendments") {
                errors.push(format!(
                    "{rel}: non-standard amendments heading `## {sec_trimmed}` (use exact `## Amendments`)"
                ));
            } else if sec_trimmed.eq_ignore_ascii_case("What no longer holds") {
                errors.push(format!(
                    "{rel}: `## {sec_trimmed}` is disallowed (record changes under `## Amendments` on the older ADR)"
                ));
            }
        }
    }

    if !has_decision {
        errors.push(format!("{rel}: missing `## Decision` section"));
    }
    if let Some(am_idx) = amendments_start
        && let Some(&(_, last_sec)) = h2_sections.last()
        && last_sec != "Amendments"
    {
        let _ = am_idx;
        errors.push(format!(
            "{rel}: `## Amendments` must be the final `## ` section (found `## {last_sec}` after it)"
        ));
    }

    let mut amendment_heading_links = Vec::new();
    let mut amendment_adr_mentions = BTreeSet::new();
    if let Some(am_idx) = amendments_start {
        let mut in_am_fence = false;
        let mut h3_count = 0usize;
        let mut cur_entry_heading: Option<&str> = None;
        let mut cur_entry_lines = 0usize;
        let flush_entry = |heading: Option<&str>, count: usize, errs: &mut Vec<String>| {
            if let Some(h) = heading
                && count > MAX_AMENDMENT_ENTRY_LINES
            {
                errs.push(format!(
                    "{rel}: amendment entry `### {h}` has {count} non-empty lines (max {MAX_AMENDMENT_ENTRY_LINES}; keep `## Amendments` as a brief cross-ADR pointer and put evolving details in `docs/internals/`)"
                ));
            }
        };
        for &line in &lines[am_idx + 1..] {
            let trimmed = line.trim_start();
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                in_am_fence = !in_am_fence;
                if cur_entry_heading.is_some() {
                    cur_entry_lines += 1;
                }
                continue;
            }
            if in_am_fence {
                if cur_entry_heading.is_some() && !line.trim().is_empty() {
                    cur_entry_lines += 1;
                }
                continue;
            }
            collect_adr_mentions(line, &mut amendment_adr_mentions);
            if let Some(h3) = line.strip_prefix("### ") {
                flush_entry(cur_entry_heading, cur_entry_lines, errors);
                h3_count += 1;
                let h3_trimmed = h3.trim();
                cur_entry_heading = Some(h3_trimmed);
                cur_entry_lines = 0;
                if let Some((date_part, links_part)) = h3_trimmed.split_once(" — ") {
                    if !is_iso_date(date_part.trim()) {
                        errors.push(format!(
                            "{rel}: invalid date in amendment heading `### {h3_trimmed}` (expected `### YYYY-MM-DD — [ADR-NNNN](NNNN-<slug>.md)`)"
                        ));
                    }
                    let links =
                        parse_adr_link_list(rel, "### Amendments entry", &num, links_part, errors);
                    amendment_heading_links.extend(links);
                } else {
                    errors.push(format!(
                        "{rel}: amendment heading `### {h3_trimmed}` must link an amending ADR (`### YYYY-MM-DD — [ADR-NNNN](NNNN-<slug>.md)`); record routine evolution in `docs/internals/` instead"
                    ));
                }
            } else if cur_entry_heading.is_some() && !line.trim().is_empty() {
                cur_entry_lines += 1;
            }
        }
        flush_entry(cur_entry_heading, cur_entry_lines, errors);
        if h3_count == 0 {
            errors.push(format!(
                "{rel}: `## Amendments` section has no `### YYYY-MM-DD — [ADR-NNNN](...)` entry"
            ));
        }
    }

    Some(AdrFile {
        rel: rel.to_owned(),
        file_name: file_name.to_owned(),
        num,
        status,
        supersedes,
        superseded_by,
        amends,
        amended_by,
        related,
        has_amendments_section: amendments_start.is_some(),
        amendment_heading_links,
        amendment_adr_mentions,
    })
}

/// Validates cross-record ADR graph invariants across a parsed set of ADRs.
pub(crate) fn validate_adr_graph(adrs: &[AdrFile], errors: &mut Vec<String>) {
    let mut by_num: BTreeMap<&str, &AdrFile> = BTreeMap::new();
    for adr in adrs {
        if let Some(prev) = by_num.insert(&adr.num, adr) {
            errors.push(format!(
                "{}: duplicate ADR number ADR-{} (also {})",
                adr.rel, adr.num, prev.rel
            ));
        }
    }

    for adr in adrs {
        // 1. Every link points to an existing ADR with the exact matching filename.
        for (label, list) in [
            ("Supersedes", &adr.supersedes),
            ("Superseded by", &adr.superseded_by),
            ("Amends", &adr.amends),
            ("Amended by", &adr.amended_by),
            ("Related", &adr.related),
            ("### Amendments entry", &adr.amendment_heading_links),
        ] {
            for link in list {
                match by_num.get(link.num.as_str()) {
                    None => errors.push(format!(
                        "{}: `{label}` references missing ADR-{}",
                        adr.rel, link.num
                    )),
                    Some(target) if target.file_name != link.target => errors.push(format!(
                        "{}: `{label}` link target `{}` does not match `{}`",
                        adr.rel, link.target, target.file_name
                    )),
                    Some(_) => {}
                }
            }
        }

        // 2. Bidirectional symmetry: `Supersedes` <-> `Superseded by`, `Amends` <-> `Amended by`.
        for link in &adr.supersedes {
            if let Some(older) = by_num.get(link.num.as_str())
                && !older.superseded_by.iter().any(|b| b.num == adr.num)
            {
                errors.push(format!(
                    "{}: ADR-{} lists `Supersedes: ADR-{}` so {} must have `Status: superseded` and list ADR-{} in `Superseded by`",
                    older.rel, adr.num, older.num, older.file_name, adr.num
                ));
            }
        }
        for link in &adr.superseded_by {
            if let Some(newer) = by_num.get(link.num.as_str())
                && !newer.supersedes.iter().any(|s| s.num == adr.num)
            {
                errors.push(format!(
                    "{}: ADR-{} lists `Superseded by: ADR-{}` so {} must list ADR-{} in `Supersedes`",
                    newer.rel, adr.num, newer.num, newer.file_name, adr.num
                ));
            }
        }
        for link in &adr.amends {
            if let Some(older) = by_num.get(link.num.as_str())
                && !older.amended_by.iter().any(|b| b.num == adr.num)
            {
                errors.push(format!(
                    "{}: ADR-{} lists `Amends: ADR-{}` so {} must list ADR-{} in `Amended by`",
                    older.rel, adr.num, older.num, older.file_name, adr.num
                ));
            }
        }
        for link in &adr.amended_by {
            if let Some(newer) = by_num.get(link.num.as_str())
                && !newer.amends.iter().any(|a| a.num == adr.num)
            {
                errors.push(format!(
                    "{}: ADR-{} lists `Amended by: ADR-{}` so {} must list ADR-{} in `Amends`",
                    newer.rel, adr.num, newer.num, newer.file_name, adr.num
                ));
            }
        }

        // 3. `## Amendments` <-> header consistency.
        if adr.status == "accepted" {
            for link in &adr.amended_by {
                if !adr.has_amendments_section || !adr.amendment_adr_mentions.contains(&link.num) {
                    errors.push(format!(
                        "{}: lists ADR-{} in `Amended by` but does not cite ADR-{} under `## Amendments`",
                        adr.rel, link.num, link.num
                    ));
                }
            }
        }
        let header_later: BTreeSet<&str> = adr
            .amended_by
            .iter()
            .chain(&adr.superseded_by)
            .map(|l| l.num.as_str())
            .collect();
        for mentioned in &adr.amendment_adr_mentions {
            if mentioned.as_str() > adr.num.as_str()
                && by_num.contains_key(mentioned.as_str())
                && !header_later.contains(mentioned.as_str())
            {
                errors.push(format!(
                    "{}: `## Amendments` cites newer ADR-{mentioned}, which is missing from `Amended by` / `Superseded by` in header",
                    adr.rel
                ));
            }
        }
    }
}

/// Validates every ADR file under `root/docs/adr/`.
pub(crate) fn check_adr_directory(root: &Path) -> Res<usize> {
    let adr_dir = root.join("docs/adr");
    let mut entries: Vec<PathBuf> = std::fs::read_dir(&adr_dir)
        .map_err(|e| format!("cannot list docs/adr: {e}"))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".md") && n != "README.md" && n != "template.md")
        })
        .collect();
    entries.sort();

    let mut errors = Vec::new();
    let mut parsed = Vec::with_capacity(entries.len());
    for path in &entries {
        let rel = super::rel(root, path);
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {rel}: {e}"))?;
        if let Some(adr) = parse_adr(&rel, file_name, &text, &mut errors) {
            parsed.push(adr);
        }
    }
    validate_adr_graph(&parsed, &mut errors);
    if errors.is_empty() {
        Ok(parsed.len())
    } else {
        Err(format!(
            "ADR schema / lineage violations:\n{}",
            errors.join("\n")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_docs(files: &[(&str, &str)]) -> Vec<String> {
        let mut errors = Vec::new();
        let mut parsed = Vec::new();
        for &(name, text) in files {
            let rel = format!("docs/adr/{name}");
            if let Some(adr) = parse_adr(&rel, name, text, &mut errors) {
                parsed.push(adr);
            }
        }
        validate_adr_graph(&parsed, &mut errors);
        errors
    }

    #[test]
    fn valid_symmetric_adr_graph_passes() {
        let errs = check_docs(&[
            (
                "0001-initial.md",
                "# ADR-0001 — Initial store\n\n\
                 - **Status:** superseded\n\
                 - **Created:** 2026-10-01\n\
                 - **Superseded by:** [ADR-0003](0003-replacement.md)\n\
                 - **Amended by:** [ADR-0002](0002-tweak.md)\n\n\
                 ## Decision\n\nInitial.\n",
            ),
            (
                "0002-tweak.md",
                "# ADR-0002 — Tweak store\n\n\
                 - **Status:** accepted\n\
                 - **Created:** 2026-10-02\n\
                 - **Amends:** [ADR-0001](0001-initial.md)\n\
                 - **Amended by:** [ADR-0003](0003-replacement.md)\n\n\
                 ## Decision\n\nTweak.\n\n\
                 ## Amendments\n\n\
                 ### 2026-10-03 — [ADR-0003](0003-replacement.md)\n\n\
                 Adjusted by [ADR-0003](0003-replacement.md).\n",
            ),
            (
                "0003-replacement.md",
                "# ADR-0003 — Replacement store\n\n\
                 - **Status:** accepted\n\
                 - **Created:** 2026-10-03\n\
                 - **Supersedes:** [ADR-0001](0001-initial.md)\n\
                 - **Amends:** [ADR-0002](0002-tweak.md)\n\
                 - **Related:** [ADR-0004](0004-related.md)\n\n\
                 ## Decision\n\nReplacement.\n",
            ),
            (
                "0004-related.md",
                "# ADR-0004 — Related contract\n\n\
                 - **Status:** accepted\n\
                 - **Created:** 2026-10-04\n\
                 - **Related:** [ADR-0003](0003-replacement.md)\n\n\
                 ## Decision\n\nContract.\n",
            ),
        ]);
        assert!(errs.is_empty(), "unexpected errors: {errs:#?}");
    }

    #[test]
    fn catches_asymmetric_lineage_unknown_keys_and_amendment_drift() {
        // 1. Unknown header key (`Audit`, `Note`, `deprecated`).
        let errs = check_docs(&[(
            "0001-bad.md",
            "# ADR-0001 — Bad\n\n\
             - **Status:** deprecated\n\
             - **Created:** 2026-10-01\n\
             - **Note:** amended\n\n\
             ## Decision\n\nText.\n",
        )]);
        assert!(
            errs.iter()
                .any(|e| e.contains("invalid status `deprecated`")),
            "{errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("unknown ADR header key `Note`")),
            "{errs:?}"
        );

        // 2. Header keys out of order.
        let errs = check_docs(&[(
            "0001-order.md",
            "# ADR-0001 — Order\n\n\
             - **Created:** 2026-10-01\n\
             - **Status:** accepted\n\n\
             ## Decision\n\nText.\n",
        )]);
        assert!(
            errs.iter()
                .any(|e| e.contains("duplicated or out of canonical order")),
            "{errs:?}"
        );

        // 3. Asymmetric Supersedes / Amends and missing `## Amendments` back-citation.
        let errs = check_docs(&[
            (
                "0001-old.md",
                "# ADR-0001 — Old\n\n\
                 - **Status:** accepted\n\
                 - **Created:** 2026-10-01\n\n\
                 ## Decision\n\nOld.\n",
            ),
            (
                "0002-mid.md",
                "# ADR-0002 — Mid\n\n\
                 - **Status:** accepted\n\
                 - **Created:** 2026-10-02\n\
                 - **Amended by:** [ADR-0003](0003-new.md)\n\n\
                 ## Decision\n\nMid.\n",
            ),
            (
                "0003-new.md",
                "# ADR-0003 — New\n\n\
                 - **Status:** accepted\n\
                 - **Created:** 2026-10-03\n\
                 - **Supersedes:** [ADR-0001](0001-old.md)\n\
                 - **Amends:** [ADR-0002](0002-mid.md)\n\n\
                 ## Decision\n\nNew.\n",
            ),
        ]);
        assert!(
            errs.iter()
                .any(|e| e.contains("0001-old.md") && e.contains("Superseded by")),
            "{errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("0002-mid.md") && e.contains("does not cite ADR-0003")),
            "{errs:?}"
        );

        // 4. `## Amendments` cites newer ADR missing from header.
        let errs = check_docs(&[
            (
                "0001-old.md",
                "# ADR-0001 — Old\n\n\
                 - **Status:** accepted\n\
                 - **Created:** 2026-10-01\n\n\
                 ## Decision\n\nOld.\n\n\
                 ## Amendments\n\n\
                 ### 2026-10-02\n\n\
                 Changed by [ADR-0002](0002-new.md).\n",
            ),
            (
                "0002-new.md",
                "# ADR-0002 — New\n\n\
                 - **Status:** accepted\n\
                 - **Created:** 2026-10-02\n\n\
                 ## Decision\n\nNew.\n",
            ),
        ]);
        assert!(
            errs.iter()
                .any(|e| e.contains("missing from `Amended by` / `Superseded by` in header")),
            "{errs:?}"
        );
    }

    #[test]
    fn catches_milestone_and_planning_markers_without_flagging_technical_terms() {
        // Technical multi-phase / percentile / IETF RFC terms pass cleanly.
        let clean = check_docs(&[(
            "0001-two-phase-drain.md",
            "# ADR-0001 — Two-phase SIGTERM drain and RFC 5802 SCRAM\n\n\
             - **Status:** accepted\n\
             - **Created:** 2026-10-01\n\n\
             ## Decision\n\n\
             Enforces 2-phase `RESTRICT`/`CASCADE`, three phases of commit, p50/p99.9 latency, \
             1M rows before row 0, and workload phase shifts.\n",
        )]);
        assert!(clean.is_empty(), "unexpected false positive: {clean:?}");

        // Milestone / phase / decision-log / P0 slug and prose markers are rejected.
        for (name, body, needle) in [
            (
                "0010-p0-data-types.md",
                "# ADR-0010 — Scalar data types\n\n- **Status:** accepted\n- **Created:** 2026-10-01\n\n## Decision\n\nTypes.\n",
                "slug `0010-p0-data-types.md` contains disallowed milestone/phase marker `p0`",
            ),
            (
                "0010-scalar-data-types.md",
                "# ADR-0010 — Data types for P0\n\n- **Status:** accepted\n- **Created:** 2026-10-01\n\n## Decision\n\nTypes.\n",
                "disallowed milestone/planning marker `P0`",
            ),
            (
                "0011-sim.md",
                "# ADR-0011 — Simulation\n\n- **Status:** accepted\n- **Created:** 2026-10-01\n\n## Decision\n\nExtended when a phase needs it.\n",
                "disallowed milestone/planning marker `when a phase`",
            ),
            (
                "0012-audit.md",
                "# ADR-0012 — Audit\n\n- **Status:** accepted\n- **Created:** 2026-10-01\n\n## Decision\n\nEvery milestone requires an audit (decision log row 9).\n",
                "disallowed milestone/planning marker `milestone`",
            ),
            (
                "0018-wal.md",
                "# ADR-0018 — WAL magic\n\n- **Status:** accepted\n- **Created:** 2026-10-01\n\n## Decision\n\nMagic `RZWAL\0\0\x07`.\n",
                "raw ASCII control byte 0x00",
            ),
        ] {
            let errs = check_docs(&[(name, body)]);
            assert!(
                errs.iter().any(|e| e.contains(needle)),
                "expected `{needle}` in {errs:?}"
            );
        }
    }

    #[test]
    fn enforces_adr_line_caps_and_cross_adr_amendments() {
        // 1. Bare dated in-place amendment heading is rejected.
        let errs = check_docs(&[(
            "0002-tweak.md",
            "# ADR-0002 — Tweak\n\n\
             - **Status:** accepted\n\
             - **Created:** 2026-10-02\n\n\
             ## Decision\n\nText.\n\n\
             ## Amendments\n\n\
             ### 2026-10-04\n\n\
             In-place tweak.\n",
        )]);
        assert!(
            errs.iter().any(|e| e.contains("must link an amending ADR")),
            "{errs:?}"
        );

        // 2. Oversized amendment entry (> 5 non-empty lines) is rejected.
        let errs = check_docs(&[
            (
                "0002-tweak.md",
                "# ADR-0002 — Tweak\n\n\
                 - **Status:** accepted\n\
                 - **Created:** 2026-10-02\n\
                 - **Amended by:** [ADR-0003](0003-next.md)\n\n\
                 ## Decision\n\nText.\n\n\
                 ## Amendments\n\n\
                 ### 2026-10-03 — [ADR-0003](0003-next.md)\n\n\
                 Line 1.\nLine 2.\nLine 3.\nLine 4.\nLine 5.\nLine 6.\n",
            ),
            (
                "0003-next.md",
                "# ADR-0003 — Next\n\n\
                 - **Status:** accepted\n\
                 - **Created:** 2026-10-03\n\
                 - **Amends:** [ADR-0002](0002-tweak.md)\n\n\
                 ## Decision\n\nNext.\n",
            ),
        ]);
        assert!(
            errs.iter()
                .any(|e| e.contains("has 6 non-empty lines (max 5")),
            "{errs:?}"
        );

        // 3. New ADR (>= 0137) exceeding 80 lines is rejected, while <= 80 passes.
        let mut long_new = String::from(
            "# ADR-0137 — New choice\n\n- **Status:** accepted\n- **Created:** 2027-01-01\n\n## Decision\n\n",
        );
        for i in 0..80 {
            long_new.push_str(&format!("Detail line {i}.\n"));
        }
        let errs = check_docs(&[("0137-new-choice.md", &long_new)]);
        assert!(
            errs.iter()
                .any(|e| e.contains("exceeds ADR cap of 80 lines")),
            "{errs:?}"
        );

        // 4. Legacy ADR (<= 0136) exceeding 100 lines is rejected.
        let mut long_legacy = String::from(
            "# ADR-0010 — Legacy choice\n\n- **Status:** accepted\n- **Created:** 2026-10-01\n\n## Decision\n\n",
        );
        for i in 0..100 {
            long_legacy.push_str(&format!("Detail line {i}.\n"));
        }
        let errs = check_docs(&[("0010-legacy-choice.md", &long_legacy)]);
        assert!(
            errs.iter()
                .any(|e| e.contains("exceeds ADR cap of 100 lines")),
            "{errs:?}"
        );
    }
}
