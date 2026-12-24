#!/usr/bin/env python3
"""The project's records: milestones (`MS-NNNN`, docs/records/milestones/), issues (`IS-XXXX`,
docs/records/issues/) and decisions (`ADR-NNNN`, docs/records/adr/). One file per record, `<id>-<slug>.md`, with
its state in front matter; see `docs/project/development-process.md`.

Usage:
  scripts/records.py issue list [--milestone MS-NNNN|active] [--status S[,S]] [--priority P1] [--all]
  scripts/records.py issue next
  scripts/records.py {milestone|adr} list [--status S[,S]] [--all]
  scripts/records.py {issue|milestone|adr} next-id
  scripts/records.py issue new TITLE --priority P1 [--milestone MS-NNNN] [--depends IS-0044,...]
                     [--split-from IS-0044]
  scripts/records.py adr new TITLE [--issue IS-XXXX[,...]] [--proposed]
      Write an accepted ADR (or `proposed` with `--proposed`) and link any `--issue` records.
      A `proposed` ADR may keep the template's text while one of its issues is open: it
      reserves the number for a later issue that writes it.
  scripts/records.py adr amend ADR-NNNN --issue IS-XXXX[,...]
      Append a dated `### YYYY-MM-DD, IS-XXXX` stub under `## Amendments` and cross-link front matter.
  scripts/records.py milestone new TITLE
  scripts/records.py milestone review MS-NNNN
      Move an active milestone with 0 open issues to `in-review` (closeout gate & user sign-off).
  scripts/records.py milestone close MS-NNNN
      Set an active or in-review milestone `done` with `closed: YYYY-MM-DD` (requires 0 open issues
      and `## Outcome`).
  scripts/records.py issue start IS-XXXX
  scripts/records.py issue close IS-XXXX [--no-adr REASON] [--no-refs REASON]
      Set an open issue `done` with `closed: YYYY-MM-DD` (requires `## Outcome`); refuses to close
      when changes touch structural/architectural paths with no linked `ADR-NNNN` unless
      `--no-adr REASON` is supplied, refuses to close engine `src/` changes without a verified
      `refs/<repo>/<path>` citation (or `--no-refs REASON`), and prints closeout reminders.
  scripts/records.py suggest CONTEXT TEXT
  scripts/records.py review list [--status open|triaged] [--reviewer NAME]
      List independent reviews in docs/records/reviews/ with optional status/reviewer filters.
  scripts/records.py check
      Validate every record, cross-reference, template placeholder (open issues and ADRs),
      unpushed commit status, local `refs/` citations on in-progress issues, suggestion-box entry,
      and review front-matter consistency; print open suggestion count and any non-blocking
      milestone-drift or open-review notes.
"""

from __future__ import annotations

import datetime
import re
import secrets
import subprocess
import sys
from collections.abc import Callable, Iterable
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BASE32 = "0123456789abcdefghjkmnpqrstvwxyz"
SEQ_NAME = re.compile(r"(\d{4})-[a-z0-9-]+\.md")
ISSUE_NAME = re.compile(r"([0-9a-hjkmnp-tv-z]{4})-[a-z0-9-]+\.md")
REF = re.compile(r"\b((?:ADR|MS)-\d{4}|IS-[0-9a-hjkmnp-tv-z]{4})\b")
PRIORITIES = ("P0", "P1", "P2", "P3")
IGNORED_FILES = frozenset({"README.md", "template.md"})


@dataclass(frozen=True)
class Kind:
    name: str
    prefix: str
    directory: Path
    statuses: tuple[str, ...]
    # Front-matter fields holding references, and the prefix their records have.
    refs: dict[str, str]
    # The section a record must have, by status (default: the "*" entry).
    sections: dict[str, str]
    id_re: re.Pattern[str]
    name_re: re.Pattern[str]
    id_form: str
    file_form: str
    sequential: bool = True


ISSUE = Kind(
    "issue",
    "IS",
    ROOT / "docs/records/issues",
    ("in-progress", "planned", "done"),
    {"milestone": "MS", "depends": "IS", "split-from": "IS", "adrs": "ADR"},
    {"done": "## Outcome", "*": "## Goal"},
    re.compile(r"IS-[0-9a-hjkmnp-tv-z]{4}"),
    ISSUE_NAME,
    "IS-XXXX",
    "XXXX-<slug>.md",
    sequential=False,
)
ADR = Kind(
    "adr",
    "ADR",
    ROOT / "docs/records/adr",
    ("proposed", "accepted", "superseded", "deprecated"),
    {
        "superseded-by": "ADR",
        "superseded-in-part-by": "ADR",
        "amended-by": "ADR",
        "issues": "IS",
    },
    {"*": "## Decision"},
    re.compile(r"ADR-\d{4}"),
    SEQ_NAME,
    "ADR-NNNN",
    "NNNN-<slug>.md",
)
MILESTONE = Kind(
    "milestone",
    "MS",
    ROOT / "docs/records/milestones",
    ("active", "in-review", "planned", "done", "dropped"),
    {},
    {"done": "## Outcome", "dropped": "## Outcome", "*": "## Goal"},
    re.compile(r"MS-\d{4}"),
    SEQ_NAME,
    "MS-NNNN",
    "NNNN-<slug>.md",
)
KINDS = {"issue": ISSUE, "milestone": MILESTONE, "adr": ADR}
CLOSED = {"done", "dropped", "superseded", "deprecated"}


@dataclass
class Record:
    kind: Kind
    path: Path
    fields: dict[str, str]
    body: str
    errors: list[str] = field(default_factory=list)

    @property
    def id(self) -> str:
        return self.fields.get("id", "")

    @property
    def status(self) -> str:
        return self.fields.get("status", "")

    @property
    def priority(self) -> str:
        return self.fields.get("priority", "")

    @property
    def title(self) -> str:
        return self.fields.get("title", "").strip('"')

    def refs(self, key: str) -> list[str]:
        return REF.findall(self.fields.get(key, ""))


def parse(kind: Kind, path: Path) -> Record:
    text = path.read_text(encoding="utf-8")
    m = re.match(r"---\n(.*?)\n---\n(.*)", text, re.DOTALL)
    if not m:
        return Record(kind, path, {}, text, ["no front matter (--- lines)"])
    fields: dict[str, str] = {}
    errors = []
    for line in m.group(1).split("\n"):
        k, sep, v = line.partition(":")
        if not sep:
            errors.append(f"front matter line without a key: {line!r}")
            continue
        fields[k.strip()] = v.strip()
    return Record(kind, path, fields, m.group(2), errors)


def load(kind: Kind, directory: Path | None = None) -> list[Record]:
    d = directory or kind.directory
    return [parse(kind, p) for p in sorted(d.glob("*.md")) if p.name not in IGNORED_FILES]


def load_all() -> list[Record]:
    return [r for k in KINDS.values() for r in load(k)]


def active_milestone(records: list[Record]) -> str | None:
    active = [r.id for r in records if r.kind is MILESTONE and r.status == "active"]
    return active[0] if active else None


def _issue_order_key(r: Record) -> tuple[str, str]:
    return (r.fields.get("created", ""), r.id)


def next_issue(records: list[Record]) -> Record | None:
    issues = [r for r in records if r.kind is ISSUE]
    started = sorted((r for r in issues if r.status == "in-progress"), key=_issue_order_key)
    if started:
        return started[0]
    done = {r.id for r in issues if r.status == "done"}
    ms = active_milestone(records)
    ready = [
        r
        for r in issues
        if r.status == "planned"
        and all(d in done for d in r.refs("depends"))
        and (r.priority == "P0" or (ms and r.fields.get("milestone") == ms))
    ]
    return min(ready, key=lambda r: (r.priority, *_issue_order_key(r)), default=None)


def check(records: list[Record]) -> list[str]:
    errors = []
    seen: dict[str, Path] = {}
    for r in records:
        k = r.kind
        errs = list(r.errors)
        m = k.name_re.fullmatch(r.path.name)
        if not k.id_re.fullmatch(r.id):
            errs.append(f"id {r.id!r} is not {k.id_form}")
        elif not m:
            errs.append(f"the file name is not {k.file_form}")
        elif f"{k.prefix}-{m.group(1)}" != r.id:
            errs.append(f"id {r.id} does not match the file name")
        if r.id in seen:
            errs.append(f"id {r.id} is also {seen[r.id].name}")
        seen.setdefault(r.id, r.path)
        if not r.title:
            errs.append("no title")
        if r.status not in k.statuses:
            errs.append(f"status {r.status!r} is not one of {', '.join(k.statuses)}")
        if k is ISSUE and r.status != "done" and r.priority not in PRIORITIES:
            errs.append(f"priority {r.priority!r} is not one of {', '.join(PRIORITIES)}")
        if k is MILESTONE and r.status in ("active", "in-review"):
            for section in ("## Exit criteria", "## Protocol"):
                if f"\n{section}\n" not in r.body:
                    errs.append(f"an {r.status} milestone has no '{section}' section")
        if k is ADR:
            if not re.fullmatch(r"\d{4}-\d\d-\d\d", r.fields.get("created", "")):
                errs.append("created is not a date (YYYY-MM-DD)")
            if (r.status == "superseded") != bool(r.refs("superseded-by")):
                errs.append("superseded-by is set exactly when the status is superseded")
        for key, prefix in k.refs.items():
            if key not in r.fields:
                continue
            value = r.fields[key]
            listed = REF.sub("", value.strip("[]")).replace(",", "").strip()
            if key == "milestone":
                if (
                    value.startswith("[")
                    or len(r.refs(key)) != 1
                    or listed
                    or not r.refs(key)[0].startswith(prefix)
                ):
                    errs.append(f"milestone is not one {prefix}-NNNN")
            elif listed or any(not x.startswith(prefix) for x in r.refs(key)):
                form = "IS-XXXX" if prefix == "IS" else f"{prefix}-NNNN"
                errs.append(f"{key} is not a list of {form} ([] or [{prefix}-0001, ...])")
        if not r.body.lstrip().startswith(f"# {r.id} — "):
            errs.append(f"the heading is not '# {r.id} — <title>'")
        section = k.sections.get(r.status, k.sections["*"])
        if f"\n{section}\n" not in r.body:
            errs.append(f"no '{section}' section")
        errors += [f"{r.kind.directory.name}/{r.path.name}: {e}" for e in errs]
    live = [r.id for r in records if r.kind is MILESTONE and r.status in ("active", "in-review")]
    if len(live) > 1:
        errors.append(f"more than one active/in-review milestone: {', '.join(live)}")
    for r in records:
        for key in r.kind.refs:
            for ref in r.refs(key):
                if ref not in seen:
                    errors.append(f"{r.kind.directory.name}/{r.path.name}: {ref} does not exist")
    by_id = {r.id: r for r in records}
    for r in records:
        if r.kind is not ADR:
            continue
        header = r.body.split("## ", 1)[0]
        for line in header.splitlines():
            if "amends" not in line.lower():
                continue
            for seg in re.findall(r"amends([^;.\n]+)", line, re.IGNORECASE):
                for target_id in (x for x in REF.findall(seg) if x.startswith("ADR-")):
                    if target_id == r.id or target_id not in by_id:
                        continue
                    target = by_id[target_id]
                    back = set(
                        target.refs("amended-by")
                        + target.refs("superseded-by")
                        + target.refs("superseded-in-part-by")
                    )
                    if r.id not in back:
                        errors.append(
                            f"adr/{target.path.name}: amended by {r.id} but missing from amended-by"
                        )
    return errors


GOAL_TEMPLATE = "What is wrong or missing now, with the figure or case that shows it, and what"
ADR_PLACEHOLDERS = (
    "What problem forces a decision now? Which constraints apply?",
    "The decision, stated so that an implementer can follow it.",
    "Describe what changed and why.",
)
SUBJECT_ISSUE = re.compile(r"\((IS-[0-9a-hjkmnp-tv-z]{4})\)\s*$")


def check_open_goals(records: list[Record]) -> list[str]:
    """An open issue's goal is written: `issue new`'s placeholder text is gone."""
    return [
        f"issues/{r.path.name}: the Goal is still the template's text"
        for r in records
        if r.kind is ISSUE and r.status != "done" and GOAL_TEMPLATE in r.body
    ]


def check_adr_placeholders(records: list[Record]) -> list[str]:
    """No ADR leaves template placeholder text unfilled, except a reservation: a `proposed` ADR
    (`adr new --proposed --issue ...`) while one of its issues is still open, so that an earlier
    issue can cite the ADR a later one writes."""
    open_issues = {r.id for r in records if r.kind is ISSUE and r.status != "done"}
    return [
        f"adr/{r.path.name}: still contains template placeholder text"
        for r in records
        if r.kind is ADR
        and any(p in r.body for p in ADR_PLACEHOLDERS)
        and not (r.status == "proposed" and set(r.refs("issues")) & open_issues)
    ]


def milestone_notes(records: list[Record]) -> list[str]:
    """Non-blocking hygiene notes when a milestone has drifted from its issues' state."""
    issues_by_ms: dict[str, list[Record]] = {}
    for r in records:
        if r.kind is ISSUE:
            ms = r.fields.get("milestone", "")
            if ms:
                issues_by_ms.setdefault(ms, []).append(r)
    notes: list[str] = []
    for r in records:
        if r.kind is not MILESTONE:
            continue
        ms_issues = issues_by_ms.get(r.id, [])
        open_count = sum(1 for i in ms_issues if i.status != "done")
        if r.status == "active" and ms_issues and open_count == 0:
            notes.append(
                f"active milestone {r.id} has 0 open issues ({len(ms_issues)}/{len(ms_issues)} done)"
                f" — run `scripts/records.py milestone review {r.id}` for closeout gate & user sign-off"
            )
        elif r.status == "in-review" and open_count > 0:
            notes.append(
                f"in-review milestone {r.id} still has {open_count} open issue(s)"
                " — resolve before closing"
            )
        elif r.status == "in-review":
            notes.append(
                f"in-review milestone {r.id} awaits closeout gate & user sign-off"
                f" (`scripts/records.py milestone close {r.id}`)"
            )
        elif r.status == "planned" and ms_issues and open_count == 0:
            notes.append(
                f"planned milestone {r.id} has all {len(ms_issues)} issues done — close or drop it"
            )
    return notes


def check_commits(records: list[Record], commits: list[tuple[str, list[str]]]) -> list[str]:
    """A commit that works on an issue (its subject ends `(IS-XXXX)`) finds the issue started:
    `in-progress` or `done`, not `planned` (`issue start`, committed with the first work).
    `commits` holds each commit's subject and the paths it changes. A commit that changes
    nothing but issue files, this issue's among them, files or plans it: not work on it."""
    status = {r.id: r.status for r in records if r.kind is ISSUE}
    errors = []
    for subject, paths in commits:
        m = SUBJECT_ISSUE.search(subject)
        if not m or status.get(m.group(1)) != "planned":
            continue
        own = f"docs/records/issues/{m.group(1)[3:]}-"
        if any(p.startswith(own) for p in paths) and all(
            p.startswith("docs/records/issues/") for p in paths
        ):
            continue
        errors.append(
            f"commit {subject!r} works on {m.group(1)}, which is planned: "
            f"scripts/records.py issue start {m.group(1)}"
        )
    return errors


def unpushed_commits(root: Path = ROOT, fallback_head: bool = True) -> list[tuple[str, list[str]]]:
    """Subject and changed paths of each commit of `origin/main..HEAD` (or of HEAD alone when
    `fallback_head` is True and that range is empty or unknown, e.g. on a shallow CI checkout).
    Shallow-boundary commits (parent truncated by e.g. `fetch-depth: 1`) are skipped because
    `git show` diffs them against the empty tree and lists every file in the repository."""

    def git(*args: str) -> list[str] | None:
        p = subprocess.run(
            ["git", "-C", str(root), *args], capture_output=True, text=True, check=False
        )
        return p.stdout.splitlines() if p.returncode == 0 else None

    shallow_lines = git("rev-parse", "--git-path", "shallow") or []
    shallow_file = (root / shallow_lines[0]) if shallow_lines else None
    shallow = (
        set(shallow_file.read_text(encoding="utf-8").splitlines())
        if shallow_file and shallow_file.is_file()
        else set()
    )
    shas = git("rev-list", "origin/main..HEAD")
    if not shas and fallback_head:
        shas = git("rev-parse", "HEAD")
    shas = shas or []
    commits = []
    for sha in shas:
        if sha in shallow:
            continue
        subject = (git("log", "-1", "--format=%s", sha) or [""])[0]
        paths = git("show", "--format=", "--name-only", sha) or []
        commits.append((subject, [p for p in paths if p]))
    return commits


def start(records: list[Record], rid: str) -> tuple[Path, list[str]]:
    """Sets a planned issue `in-progress`; returns its path and the other issues in progress."""
    r = next((x for x in records if x.kind is ISSUE and x.id == rid), None)
    if r is None:
        raise ValueError(f"{rid} does not exist")
    if r.status != "planned":
        raise ValueError(f"{rid} is {r.status}, not planned")
    text = r.path.read_text(encoding="utf-8")
    r.path.write_text(
        text.replace("\nstatus: planned\n", "\nstatus: in-progress\n", 1), encoding="utf-8"
    )
    others = [x.id for x in records if x.kind is ISSUE and x.status == "in-progress"]
    return r.path, others


def close(
    records: list[Record],
    rid: str,
    today: str | None = None,
    *,
    paths: list[str] | None = None,
    no_adr: str | None = None,
    no_refs: str | None = None,
    refs_root: Path | None = None,
) -> Path:
    """Sets an open issue `done` with `closed: YYYY-MM-DD`; requires an `## Outcome` section,
    an explicit `no_adr` reason when `paths` touch structural files without a linked `ADR-NNNN`,
    and a verified `refs/<repo>/<path>` citation (or explicit `no_refs` reason) when `paths`
    touch engine `src/` code."""
    r = next((x for x in records if x.kind is ISSUE and x.id == rid), None)
    if r is None:
        raise ValueError(f"{rid} does not exist")
    if r.status == "done":
        raise ValueError(f"{rid} is already done")
    if "\n## Outcome\n" not in r.body:
        raise ValueError(f"{rid} has no '## Outcome' section")
    if no_adr is not None and not no_adr.strip():
        raise ValueError("--no-adr requires a non-empty reason")
    if no_refs is not None and not no_refs.strip():
        raise ValueError("--no-refs requires a non-empty reason")
    if not r.refs("adrs"):
        touched = [p for p in (paths or []) if _is_structural_path(p)]
        if touched and no_adr is None:
            sample = ", ".join(touched[:4]) + ("…" if len(touched) > 4 else "")
            raise ValueError(
                f"{rid} has no linked 'adrs:' and changes touch structural path(s) ({sample}): "
                f"link an ADR (`scripts/records.py adr new TITLE --issue {rid}` or "
                f'`adr amend ADR-NNNN --issue {rid}`) or pass `--no-adr "reason"`'
            )
    citations = _record_ref_citations(r, records)
    effective_refs_root = refs_root if refs_root is not None else ROOT / "refs"
    missing_refs = _missing_local_refs(citations, effective_refs_root)
    if missing_refs:
        sample = ", ".join(missing_refs[:4]) + ("…" if len(missing_refs) > 4 else "")
        raise ValueError(
            f"{rid} cites missing local reference path(s) ({sample}): "
            "verify every `refs/<repo>/<path>` citation against `refs/`"
        )
    engine_touched = [p for p in (paths or []) if _is_engine_src_path(p)]
    if engine_touched and not citations and no_refs is None:
        sample = ", ".join(engine_touched[:4]) + ("…" if len(engine_touched) > 4 else "")
        raise ValueError(
            f"{rid} changes engine code ({sample}) with no `refs/<repo>/<path>` citation in "
            "the issue or linked ADRs: study 2-3 engines in `refs/` "
            "(see `docs/project/references.md`) and cite verified paths under `## References`, "
            'or pass `--no-refs "reason"` for trivial/mechanical fixes'
        )
    date = today or datetime.datetime.now(datetime.UTC).date().isoformat()
    text = r.path.read_text(encoding="utf-8")
    text = text.replace(f"\nstatus: {r.status}\n", "\nstatus: done\n", 1)
    if "closed" not in r.fields:
        text = text.replace("\n---\n", f"\nclosed: {date}\n---\n", 1)
    r.path.write_text(text, encoding="utf-8")
    return r.path


def _milestone_open_issues(records: list[Record], mid: str) -> list[str]:
    return [
        x.id
        for x in records
        if x.kind is ISSUE and x.fields.get("milestone") == mid and x.status != "done"
    ]


def review_milestone(records: list[Record], mid: str) -> Path:
    """Moves an active milestone with 0 open issues to `in-review`."""
    r = next((x for x in records if x.kind is MILESTONE and x.id == mid), None)
    if r is None:
        raise ValueError(f"{mid} does not exist")
    if r.status != "active":
        raise ValueError(f"{mid} is {r.status}, not active")
    open_issues = _milestone_open_issues(records, mid)
    if open_issues:
        raise ValueError(f"{mid} still has open issues: {', '.join(open_issues)}")
    for section in ("## Exit criteria", "## Protocol"):
        if f"\n{section}\n" not in r.body:
            raise ValueError(f"{mid} has no '{section}' section")
    text = r.path.read_text(encoding="utf-8")
    r.path.write_text(
        text.replace("\nstatus: active\n", "\nstatus: in-review\n", 1), encoding="utf-8"
    )
    return r.path


def close_milestone(records: list[Record], mid: str, today: str | None = None) -> Path:
    """Sets an active or in-review milestone `done` with `closed: YYYY-MM-DD`; requires 0 open
    issues and an `## Outcome` section."""
    r = next((x for x in records if x.kind is MILESTONE and x.id == mid), None)
    if r is None:
        raise ValueError(f"{mid} does not exist")
    if r.status not in ("active", "in-review"):
        raise ValueError(f"{mid} is {r.status}, not active or in-review")
    open_issues = _milestone_open_issues(records, mid)
    if open_issues:
        raise ValueError(f"{mid} still has open issues: {', '.join(open_issues)}")
    if "\n## Outcome\n" not in r.body:
        raise ValueError(f"{mid} has no '## Outcome' section")
    date = today or datetime.datetime.now(datetime.UTC).date().isoformat()
    text = r.path.read_text(encoding="utf-8")
    text = text.replace(f"\nstatus: {r.status}\n", "\nstatus: done\n", 1)
    if "closed" not in r.fields:
        text = text.replace("\n---\n", f"\nclosed: {date}\n---\n", 1)
    r.path.write_text(text, encoding="utf-8")
    return r.path


SUGGESTION = re.compile(r"- \d{4}-\d\d-\d\d \([^)]+\): \S")
STRUCTURAL_HINTS = (
    "Cargo.toml",
    "web/package.json",
    "crates/rizzdb/src/lib.rs",
    "/codec.rs",
    "/format.rs",
    "/manifest.rs",
    "/schema.rs",
    "/wire.rs",
    "crates/rizzdb-index/src/fts/",
    "crates/rizzdb-lsm/src/encoding/",
    "crates/rizzdb-query/src/sql/",
    ".github/workflows/",
)


def _is_structural_path(path: str) -> bool:
    for hint in STRUCTURAL_HINTS:
        if hint.endswith("/"):
            if path.startswith(hint) or f"/{hint}" in path:
                return True
        elif path == hint or path.endswith(hint):
            return True
    return False


ENGINE_SRC_PREFIXES = (
    "crates/rizzdb-core/src/",
    "crates/rizzdb-log/src/",
    "crates/rizzdb-lsm/src/",
    "crates/rizzdb-store/src/",
    "crates/rizzdb-index/src/",
    "crates/rizzdb-txn/src/",
    "crates/rizzdb-sql/src/",
    "crates/rizzdb-exec/src/",
    "crates/rizzdb-query/src/",
    "crates/rizzdb-server/src/",
)
REF_PATH_RE = re.compile(r"(?<![A-Za-z0-9_.-])refs/([a-z0-9][a-z0-9_-]*)/([A-Za-z0-9_./-]+)")


def _is_engine_src_path(path: str) -> bool:
    return any(path.startswith(prefix) for prefix in ENGINE_SRC_PREFIXES)


def extract_ref_citations(text: str) -> list[tuple[str, str]]:
    """Return unique `(repo, subpath)` pairs cited as `refs/<repo>/<subpath>` outside code fences."""
    seen: set[tuple[str, str]] = set()
    out: list[tuple[str, str]] = []
    in_fence = False
    for line in text.splitlines():
        if line.strip().startswith("```"):
            in_fence = not in_fence
            continue
        if in_fence:
            continue
        for m in REF_PATH_RE.finditer(line):
            repo = m.group(1)
            sub = m.group(2).rstrip(".")
            if not sub or sub == "/":
                continue
            pair = (repo, sub)
            if pair not in seen:
                seen.add(pair)
                out.append(pair)
    return out


def _record_ref_citations(issue_rec: Record, records: list[Record]) -> list[tuple[str, str]]:
    """Return `refs/<repo>/<subpath>` citations from `issue_rec` and any linked ADRs."""
    by_id = {r.id: r for r in records if r.kind is ADR}
    seen: set[tuple[str, str]] = set()
    out: list[tuple[str, str]] = []
    sources = [issue_rec.body] + [by_id[aid].body for aid in issue_rec.refs("adrs") if aid in by_id]
    for body in sources:
        for pair in extract_ref_citations(body):
            if pair not in seen:
                seen.add(pair)
                out.append(pair)
    return out


def _missing_local_refs(citations: list[tuple[str, str]], refs_root: Path) -> list[str]:
    """Verify cited paths for any repo currently cloned under `refs_root`. Repos not cloned
    locally (for example, in CI checkouts without `refs/`) are skipped."""
    missing: list[str] = []
    for repo, sub in citations:
        repo_dir = refs_root / repo
        if not repo_dir.is_dir():
            continue
        if not (repo_dir / sub).exists():
            missing.append(f"refs/{repo}/{sub}")
    return missing


def check_ref_citations(records: list[Record], refs_root: Path | None = None) -> list[str]:
    """Validate `refs/<repo>/<path>` citations in `in-progress` issues and their linked ADRs
    against locally cloned repositories under `refs/`."""
    effective_refs_root = refs_root if refs_root is not None else ROOT / "refs"
    if not effective_refs_root.is_dir():
        return []
    errors: list[str] = []
    for r in records:
        if r.kind is not ISSUE or r.status != "in-progress":
            continue
        citations = _record_ref_citations(r, records)
        for missing in _missing_local_refs(citations, effective_refs_root):
            errors.append(
                f"issues/{r.path.name}: cited reference path {missing} does not exist locally"
            )
    return errors


def _open_suggestion_lines(text: str) -> tuple[bool, list[str]]:
    _, found, rest = text.partition("\n## Open\n")
    if not found:
        return False, []
    return True, rest.split("\n## ")[0].splitlines()


def count_suggestions(text: str) -> int:
    """Number of open `- ` entries under `## Open` in docs/project/suggestions.md."""
    found, lines = _open_suggestion_lines(text)
    if not found:
        return 0
    return sum(1 for line in lines if line.startswith("- "))


def check_suggestions(text: str, ids: set[str]) -> list[str]:
    """The entries under `## Open` of the suggestion box: each starts `- YYYY-MM-DD (context): `,
    continues on lines indented by two spaces, and names only records that exist."""
    errors = []
    found, lines = _open_suggestion_lines(text)
    if not found:
        return ["suggestions.md: no '## Open' section"]
    for n, line in enumerate(lines, 1):
        if not line.strip():
            continue
        if line.startswith("- ") and not SUGGESTION.match(line):
            errors.append(f"suggestions.md: open entry {n} is not '- YYYY-MM-DD (context): text'")
        elif not line.startswith(("- ", "  ")):
            errors.append(f"suggestions.md: open line {n} is neither an entry nor indented by two")
        for ref in REF.finditer(line):
            if ref.group(0) not in ids:
                errors.append(f"suggestions.md: {ref.group(0)} does not exist")
    return errors


def add_suggestion(
    path: Path, context: str, text: str, ids: set[str], today: str | None = None
) -> str:
    """Append a dated entry under `## Open` in docs/project/suggestions.md and return the line written."""
    ctx = " ".join(context.split())
    body = " ".join(text.split())
    if not ctx or ")" in ctx:
        raise ValueError("context must be non-empty and contain no ')'")
    if not body:
        raise ValueError("suggestion text must be non-empty")
    date = today or datetime.datetime.now(datetime.UTC).date().isoformat()
    entry = f"- {date} ({ctx}): {body}"
    for ref in REF.finditer(entry):
        if ref.group(0) not in ids:
            raise ValueError(f"{ref.group(0)} does not exist")
    content = path.read_text(encoding="utf-8")
    before, found, after = content.partition("\n## Open\n")
    if not found:
        raise ValueError(f"{path.name}: no '## Open' section")
    open_block, sep, tail = after.partition("\n## ")
    stripped = open_block.rstrip("\n")
    if stripped:
        new_open = stripped + "\n" + entry + "\n"
    else:
        new_open = "\n" + entry + "\n"
    updated = before + "\n## Open\n" + new_open + (("\n## " + tail) if sep else "")
    path.write_text(updated, encoding="utf-8")
    return entry


REVIEW_STATUSES = ("open", "triaged")
REVIEW_NAME = re.compile(r"^(\d{4}-\d{2}-\d{2})-([a-z0-9-]+)\.md$")
REVIEW_DATE = re.compile(r"^\d{4}-\d{2}-\d{2}$")


@dataclass(frozen=True)
class Review:
    path: Path
    date: str
    reviewer: str
    commit: str
    status: str
    scope: str
    has_front_matter: bool
    has_triage: bool
    errors: list[str] = field(default_factory=list)


def _has_triage_section(text: str) -> bool:
    in_fence = False
    for line in text.splitlines():
        stripped = line.strip()
        if stripped.startswith("```"):
            in_fence = not in_fence
            continue
        if not in_fence and stripped == "## Triage":
            return True
    return False


def _strip_fm_value(raw: str) -> str:
    val = raw.strip()
    if val.startswith('"') and val.endswith('"') and len(val) >= 2:
        return val[1:-1]
    val = re.sub(r"\s+#.*$", "", val).strip()
    return val.strip('"')


def parse_review(path: Path) -> Review:
    text = path.read_text(encoding="utf-8")
    m = re.match(r"---\n(.*?)\n---\n(.*)", text, re.DOTALL)
    has_fm = m is not None
    body = m.group(2) if m else text
    has_triage = _has_triage_section(body)
    fields: dict[str, str] = {}
    errors: list[str] = []
    if m:
        for line in m.group(1).split("\n"):
            if not line.strip() or line.lstrip().startswith("#"):
                continue
            k, sep, v = line.partition(":")
            if not sep:
                errors.append(f"{path.name}: front matter line without a key: {line!r}")
                continue
            fields[k.strip()] = _strip_fm_value(v)

    name_m = REVIEW_NAME.match(path.name)
    default_date = name_m.group(1) if name_m else "-"
    default_reviewer = name_m.group(2) if name_m else "-"

    date = fields.get("date", default_date) if has_fm else default_date
    reviewer = fields.get("reviewer", default_reviewer) if has_fm else default_reviewer
    commit = fields.get("commit", "-") if has_fm else "-"
    scope = fields.get("scope", "") if has_fm else ""
    if has_fm:
        status = fields.get("status", "")
        if not status:
            errors.append(
                f"{path.name}: front matter missing 'status' ({'/'.join(REVIEW_STATUSES)})"
            )
            status = "triaged" if has_triage else "open"
        elif status not in REVIEW_STATUSES:
            errors.append(
                f"{path.name}: invalid review status {status!r} (expected {'/'.join(REVIEW_STATUSES)})"
            )
        if "date" in fields and not REVIEW_DATE.match(fields["date"]):
            errors.append(
                f"{path.name}: invalid review date {fields['date']!r} (expected YYYY-MM-DD)"
            )
        if status == "triaged" and not has_triage:
            errors.append(f"{path.name}: status is 'triaged' without a '## Triage' section")
        elif status == "open" and has_triage:
            errors.append(
                f"{path.name}: has a '## Triage' section while status is still 'open' "
                "(set `status: triaged`)"
            )
    else:
        status = "triaged" if has_triage else "open"

    return Review(
        path=path,
        date=date or "-",
        reviewer=reviewer or "-",
        commit=commit or "-",
        status=status,
        scope=scope,
        has_front_matter=has_fm,
        has_triage=has_triage,
        errors=errors,
    )


def load_reviews(directory: Path | None = None) -> list[Review]:
    """Return sorted Review entries for markdown reports under docs/records/reviews/."""
    reviews_dir = directory if directory is not None else ROOT / "docs/records/reviews"
    if not reviews_dir.is_dir():
        return []
    return [
        parse_review(path)
        for path in sorted(reviews_dir.glob("*.md"))
        if path.name not in IGNORED_FILES
    ]


def check_reviews(directory: Path | None = None) -> list[str]:
    """Validate front matter and `status` <-> `## Triage` consistency across docs/records/reviews/."""
    return [err for r in load_reviews(directory) for err in r.errors]


def review_notes(directory: Path | None = None) -> list[str]:
    """Non-blocking reminder when docs/records/reviews/ has open reviews awaiting triage."""
    open_reviews = [r.path.name for r in load_reviews(directory) if r.status == "open"]
    if not open_reviews:
        return []
    return [
        (
            f"{len(open_reviews)} open review(s) in docs/records/reviews/: "
            f"{', '.join(open_reviews)} (triage with `## Triage` and `status: triaged`)"
        )
    ]


def format_reviews(items: list[Review], root: Path = ROOT) -> str:
    if not items:
        return "(none)"
    rows = []
    for r in items:
        try:
            display = str(r.path.relative_to(root))
        except ValueError:
            display = r.path.name
        rows.append((r.status, r.date, r.reviewer, r.commit, display))
    headers = ("status", "date", "reviewer", "commit", "file")
    widths = [max(len(h), *(len(row[i]) for row in rows)) for i, h in enumerate(headers)]
    lines = ["  ".join(h.ljust(w) for h, w in zip(headers, widths, strict=True)).rstrip()]
    for row in rows:
        lines.append("  ".join(v.ljust(w) for v, w in zip(row, widths, strict=True)).rstrip())
    return "\n".join(lines)


def link_front_matter_list(path: Path, key: str, item_id: str) -> bool:
    """Add `item_id` to a record's `<key>: [...]` front-matter list; returns True if modified."""
    text = path.read_text(encoding="utf-8")
    m = re.match(r"(---\n)(.*?)(\n---\n.*)", text, re.DOTALL)
    if not m:
        raise ValueError(f"{path.name}: no front matter")
    fm_lines = m.group(2).split("\n")
    prefix = f"{key}:"
    for idx, line in enumerate(fm_lines):
        if line.startswith(prefix):
            existing = REF.findall(line)
            if item_id in existing:
                return False
            existing.append(item_id)
            fm_lines[idx] = f"{key}: " + ref_list(existing)
            path.write_text(m.group(1) + "\n".join(fm_lines) + m.group(3), encoding="utf-8")
            return True
    fm_lines.append(f"{key}: [{item_id}]")
    path.write_text(m.group(1) + "\n".join(fm_lines) + m.group(3), encoding="utf-8")
    return True


def link_issue_adr(issue_path: Path, adr_id: str) -> bool:
    """Add `adr_id` to an issue's `adrs: [...]` front matter; returns True if modified."""
    return link_front_matter_list(issue_path, "adrs", adr_id)


def _parse_issue_ids(
    raw: str, issues_records: list[Record] | None
) -> tuple[list[str], list[Record]]:
    issue_ids = REF.findall(raw)
    leftover = REF.sub("", raw).replace(",", "").strip()
    if not issue_ids or leftover or any(not i.startswith("IS-") for i in issue_ids):
        raise ValueError(f"--issue {raw!r} is not one or more IS-XXXX")
    linked: list[Record] = []
    if issues_records is not None:
        by_id = {r.id: r for r in issues_records if r.kind is ISSUE}
        for iid in issue_ids:
            if iid not in by_id:
                raise ValueError(f"issue {iid!r} does not exist")
            linked.append(by_id[iid])
    return issue_ids, linked


def amend_adr(
    records: list[Record],
    adr_id: str,
    raw_issues: str,
    issues_records: list[Record],
    today: str | None = None,
) -> Path:
    """Append a dated amendment stub to `adr_id` and cross-link the ADR and issue front matters."""
    adr_rec = next((x for x in records if x.kind is ADR and x.id == adr_id), None)
    if adr_rec is None:
        raise ValueError(f"{adr_id} does not exist")
    issue_ids, linked_issues = _parse_issue_ids(raw_issues, issues_records)
    date = today or datetime.datetime.now(datetime.UTC).date().isoformat()
    for iid in issue_ids:
        link_front_matter_list(adr_rec.path, "issues", iid)
    text = adr_rec.path.read_text(encoding="utf-8").rstrip("\n")
    heading = f"### {date}, {', '.join(issue_ids)}"
    stub = f"\n\n{heading}\n\nDescribe what changed and why.\n"
    if re.search(r"^## Amendments\b", text, re.MULTILINE):
        updated = text + stub
    else:
        updated = text + "\n\n## Amendments" + stub
    adr_rec.path.write_text(updated, encoding="utf-8")
    for issue_rec in linked_issues:
        link_issue_adr(issue_rec.path, adr_id)
    return adr_rec.path


def working_paths(root: Path = ROOT) -> list[str]:
    """Paths touched in unpushed commits (`origin/main..HEAD`) or the working tree (best effort).
    Never falls back to `HEAD` when `origin/main..HEAD` is empty, avoiding false positives from
    the previous commit."""
    paths: set[str] = {p for _, ps in unpushed_commits(root, fallback_head=False) for p in ps}
    p = subprocess.run(
        ["git", "-C", str(root), "status", "--porcelain"],
        capture_output=True,
        text=True,
        check=False,
    )
    if p.returncode == 0:
        for line in p.stdout.splitlines():
            if len(line) > 3:
                paths.add(line[3:].split(" -> ")[-1].strip())
    return sorted(paths)


# ADRs whose amendments change PostgreSQL-visible semantics (types and dispatch, the dialect,
# the binder's coercion): closing an issue linked to one reminds to update the compatibility record.
COMPAT_ADRS = {"ADR-0026", "ADR-0058", "ADR-0062"}


def close_reminders(
    record: Record,
    open_suggestions: int,
    paths: list[str] | None = None,
    records: list[Record] | None = None,
    *,
    no_adr: str | None = None,
    no_refs: str | None = None,
) -> list[str]:
    """Closeout reminders for ADR coverage, reference check, suggestion box, and milestone hygiene."""
    notes: list[str] = []
    if not record.refs("adrs"):
        if no_adr is not None:
            notes.append(f"ADR check acknowledged (--no-adr): {' '.join(no_adr.split())}")
        else:
            touched = [p for p in (paths or []) if _is_structural_path(p)]
            if touched:
                sample = ", ".join(touched[:4]) + ("…" if len(touched) > 4 else "")
                notes.append(
                    f"no 'adrs:' linked and changes touch {sample} — check whether an ADR or "
                    f"amendment is needed (scripts/records.py adr new TITLE --issue {record.id} "
                    f"or adr amend ADR-NNNN --issue {record.id})"
                )
            else:
                notes.append(
                    f"no 'adrs:' linked — if {record.id} made or changed a lasting design, "
                    f"contract, or stack decision, add or amend an ADR"
                )
    if no_refs is not None:
        notes.append(f"Reference check acknowledged (--no-refs): {' '.join(no_refs.split())}")
    compat = sorted(COMPAT_ADRS & set(record.refs("adrs")))
    if compat:
        notes.append(
            f"linked {', '.join(compat)} — if the issue changed PostgreSQL-visible behavior, "
            "update docs/user/reference/postgresql-compatibility.md"
        )
    notes.append(
        f"suggestions box has {open_suggestions} open (triage at milestone close); include "
        "'Friction / suggestions:' in the close report"
    )
    if records is not None:
        notes.extend(milestone_notes(records))
    return notes


def remote_record_files(kind: Kind, fetch: bool = True) -> tuple[list[str], str | None]:
    """Record filenames on `origin/main` for `kind`, fetching first when `fetch` is True.
    Returns `(filenames, warning)` where `warning` is set only if `fetch` fails."""
    rel_dir = kind.directory.relative_to(ROOT).as_posix()
    warning: str | None = None
    if fetch:
        try:
            p = subprocess.run(
                ["git", "-C", str(ROOT), "fetch", "--quiet", "origin", "main"],
                capture_output=True,
                text=True,
                check=False,
                timeout=10,
            )
            if p.returncode != 0:
                detail = p.stderr.strip() or f"exit {p.returncode}"
                warning = f"could not fetch origin/main ({detail}); using local refs"
        except (OSError, subprocess.TimeoutExpired) as e:
            warning = f"could not fetch origin/main ({e}); using local refs"
    try:
        p = subprocess.run(
            ["git", "-C", str(ROOT), "ls-tree", "--name-only", "origin/main", f"{rel_dir}/"],
            capture_output=True,
            text=True,
            check=False,
            timeout=5,
        )
    except (OSError, subprocess.TimeoutExpired):
        return [], warning
    if p.returncode != 0:
        return [], warning
    names = [
        Path(line).name
        for line in p.stdout.splitlines()
        if line.endswith(".md") and Path(line).name not in IGNORED_FILES
    ]
    return names, warning


def _seq_numbers(records: list[Record], extra_names: Iterable[str] = ()) -> list[int]:
    nums = [
        int(r.id.split("-", 1)[1])
        for r in records
        if "-" in r.id and r.id.split("-", 1)[1].isdigit()
    ]
    for name in extra_names:
        m = SEQ_NAME.fullmatch(name)
        if m:
            nums.append(int(m.group(1)))
    return nums


def next_seq_id(records: list[Record], extra_names: Iterable[str] = ()) -> int:
    return max(_seq_numbers(records, extra_names), default=0) + 1


def new_issue_code(existing_ids: set[str], rng: Callable[[str], str] = secrets.choice) -> str:
    """Return a free 4-char lowercase Crockford Base32 issue code with at least one letter."""
    for _ in range(1000):
        code = "".join(rng(BASE32) for _ in range(4))
        if not code.isdigit() and f"IS-{code}" not in existing_ids:
            return code
    raise RuntimeError("failed to generate a unique issue id")


def next_id(
    kind: Kind,
    records: list[Record],
    extra_names: Iterable[str] = (),
    rng: Callable[[str], str] = secrets.choice,
) -> str:
    if kind.sequential:
        return f"{kind.prefix}-{next_seq_id(records, extra_names):04d}"
    existing = {r.id for r in records}
    for name in extra_names:
        m = kind.name_re.fullmatch(name)
        if m:
            existing.add(f"{kind.prefix}-{m.group(1)}")
    return f"{kind.prefix}-{new_issue_code(existing, rng)}"


def table(records: list[Record]) -> str:
    if records and records[0].kind is ISSUE:
        st = ISSUE.statuses
        records = sorted(
            records,
            key=lambda r: (
                st.index(r.status) if r.status in st else 9,
                r.priority or "P9",
                *_issue_order_key(r),
            ),
        )
        head = ("id", "status", "pri", "milestone", "depends")
        cols = [
            (
                r.id,
                r.status,
                r.priority or "-",
                r.fields.get("milestone", "-"),
                ",".join(r.refs("depends")),
            )
            for r in records
        ]
    elif records and records[0].kind is MILESTONE:
        records = sorted(records, key=lambda r: r.id)
        head = ("id", "status", "created", "closed")
        cols = [
            (r.id, r.status, r.fields.get("created", ""), r.fields.get("closed", "-"))
            for r in records
        ]
    else:
        records = sorted(records, key=lambda r: r.id)
        head = ("id", "status", "created", "superseded/amended by")
        cols = [
            (
                r.id,
                r.status,
                r.fields.get("created", ""),
                ",".join(
                    r.refs("superseded-by") + r.refs("superseded-in-part-by") + r.refs("amended-by")
                ),
            )
            for r in records
        ]
    rows = [head, *cols]
    titles = ["title"] + [r.title for r in records]
    widths = [max(len(row[c]) for row in rows) for c in range(len(head))]
    return "\n".join(
        "  ".join(row[c].ljust(widths[c]) for c in range(len(head))) + "  " + t
        for row, t in zip(rows, titles, strict=True)
    )


def slug(title: str) -> str:
    out: list[str] = []
    for w in re.findall(r"[a-z0-9]+", title.lower()):
        if len("-".join([*out, w])) > 48:
            break
        out.append(w)
    return "-".join(out)


def ref_list(items: list[str]) -> str:
    return "[" + ", ".join(items) + "]"


def new(
    kind: Kind,
    records: list[Record],
    title: str,
    options: dict[str, str],
    directory: Path | None = None,
    today: str | None = None,
    issues_records: list[Record] | None = None,
    extra_names: Iterable[str] = (),
    rng: Callable[[str], str] = secrets.choice,
) -> Path:
    if not title.strip() or title.startswith("-"):
        raise ValueError(f"invalid title {title!r} (empty or starts with '-')")
    rid = next_id(kind, records, extra_names=extra_names, rng=rng)
    code = rid.split("-", 1)[1]
    title = title.replace('"', "'")
    date = today or datetime.datetime.now(datetime.UTC).date().isoformat()
    lines = ["---", f"id: {rid}", f'title: "{title}"']
    linked_issues: list[Record] = []
    if kind is ISSUE:
        priority = options.get("priority", "")
        if priority not in PRIORITIES:
            raise ValueError(f"priority {priority!r} is not one of {', '.join(PRIORITIES)}")
        lines += ["status: planned", f"priority: {priority}"]
        if options.get("milestone"):
            lines.append(f"milestone: {options['milestone']}")
        depends = REF.findall(options.get("depends", ""))
        lines.append("depends: " + ref_list(depends))
        if options.get("split-from"):
            lines.append(f"split-from: {options['split-from']}")
        lines += [
            f"created: {date}",
            "---",
            "",
            f"# {rid} — {title}",
            "",
            "## Goal",
            "",
            "What is wrong or missing now, with the figure or case that shows it, and what",
            "will be true when the issue closes.",
            "",
        ]
    elif kind is MILESTONE:
        lines += [
            "status: planned",
            f"created: {date}",
            "---",
            "",
            f"# {rid} — {title}",
            "",
            "## Goal",
            "",
            "Why this milestone, and what will be true at its end. Exit criteria",
            "and a protocol are set with the user before it becomes active.",
            "",
        ]
    else:
        adr_status = "proposed" if options.get("proposed") else "accepted"
        lines += [f"status: {adr_status}", f"created: {date}"]
        if options.get("issue"):
            issue_ids, linked_issues = _parse_issue_ids(options["issue"], issues_records)
            lines.append("issues: " + ref_list(issue_ids))
        lines += ["---", "", f"# {rid} — {title}", ""]
        for section, text in [
            ("Context", "What problem forces a decision now? Which constraints apply?"),
            ("Decision", "The decision, stated so that an implementer can follow it."),
            ("Alternatives considered", "- **Option A:** why not."),
            ("Consequences", "What becomes easier, what becomes harder, what to revisit and when."),
            ("References", "- Verified `refs/<repo>/<path>` pointers studied (or `n/a`)."),
        ]:
            lines += [f"## {section}", "", text, ""]
    path = (directory or kind.directory) / f"{code}-{slug(title)}.md"
    path.write_text("\n".join(lines), encoding="utf-8")
    for issue_rec in linked_issues:
        link_issue_adr(issue_rec.path, rid)
    return path


def option(args: list[str], name: str) -> str | None:
    if name in args:
        k = args.index(name)
        if k + 1 >= len(args):
            raise ValueError(f"{name} needs a value")
        value = args[k + 1]
        del args[k : k + 2]
        return value
    return None


def _remote_names_for_alloc(kind: Kind, records: list[Record]) -> list[str]:
    remote_names, warning = remote_record_files(kind, fetch=kind.sequential)
    if warning:
        print(f"records.py: warning: {warning}", file=sys.stderr)
    if kind.sequential and remote_names:
        local_max = max(_seq_numbers(records), default=0)
        remote_max = max(_seq_numbers([], remote_names), default=0)
        if remote_max > local_max:
            print(
                f"records.py: note: origin/main already has {kind.prefix}-{remote_max:04d}; "
                f"using {kind.prefix}-{remote_max + 1:04d}",
                file=sys.stderr,
            )
    return remote_names


def _wants_help(argv: list[str]) -> bool:
    if not argv:
        return False
    if argv[0] in ("-h", "--help"):
        return True
    if argv[0] == "suggest":
        return len(argv) == 2 and argv[1] in ("-h", "--help")
    return any(a in ("-h", "--help") for a in argv[1:])


def main(argv: list[str]) -> int:
    try:
        if _wants_help(argv):
            print(__doc__)
            return 0
        if argv[:1] == ["check"]:
            records = load_all()
            errors = check(records) + check_open_goals(records) + check_adr_placeholders(records)
            errors += check_ref_citations(records)
            errors += check_commits(records, unpushed_commits())
            errors += check_reviews()
            suggestions = ROOT / "docs/project/suggestions.md"
            open_suggestions = 0
            if suggestions.exists():
                sug_text = suggestions.read_text(encoding="utf-8")
                errors += check_suggestions(sug_text, {r.id for r in records})
                open_suggestions = count_suggestions(sug_text)
            for e in errors:
                print(e, file=sys.stderr)
            if errors:
                return 1
            print(f"records: {len(records)} ok (suggestions: {open_suggestions} open)")
            for note in milestone_notes(records) + review_notes():
                print(f"records: note: {note}", file=sys.stderr)
            return 0
        if argv[:1] == ["suggest"]:
            if len(argv) != 3:
                raise ValueError("suggest takes CONTEXT TEXT")
            suggestions = ROOT / "docs/project/suggestions.md"
            ids = {r.id for r in load_all()}
            print(add_suggestion(suggestions, argv[1], argv[2], ids))
            return 0
        if argv[:1] == ["review"]:
            if len(argv) < 2 or argv[1] != "list":
                raise ValueError("review supports only `review list`")
            rargs = list(argv[2:])
            status_filter = option(rargs, "--status")
            reviewer_filter = option(rargs, "--reviewer")
            if rargs:
                raise ValueError(f"unknown argument(s) for review list: {' '.join(rargs)}")
            allowed = set(status_filter.split(",")) if status_filter else None
            if allowed is not None:
                invalid = sorted(allowed - set(REVIEW_STATUSES))
                if invalid:
                    raise ValueError(
                        f"unknown review status {', '.join(invalid)} "
                        f"(expected {'/'.join(REVIEW_STATUSES)})"
                    )
            chosen_reviews = [
                r
                for r in load_reviews()
                if (allowed is None or r.status in allowed)
                and (not reviewer_filter or r.reviewer.lower() == reviewer_filter.lower())
            ]
            print(format_reviews(chosen_reviews))
            return 0
        if len(argv) < 2 or argv[0] not in KINDS:
            print(__doc__, file=sys.stderr)
            return 2
        kind, cmd, args = KINDS[argv[0]], argv[1], list(argv[2:])
        records = load(kind)
        if cmd == "list":
            everything = "--all" in args
            statuses = option(args, "--status")
            priority = option(args, "--priority")
            milestone = option(args, "--milestone")
            if milestone == "active":
                milestone = active_milestone(load(MILESTONE)) or "-"
            chosen = [
                r
                for r in records
                if (everything or statuses or r.status not in CLOSED)
                and (not statuses or r.status in statuses.split(","))
                and (not priority or r.priority == priority)
                and (not milestone or r.fields.get("milestone") == milestone)
            ]
            print(table(chosen) if chosen else "(none)")
        elif cmd == "next" and kind is ISSUE:
            r = next_issue(load(ISSUE) + load(MILESTONE))
            print(
                f"{r.path.relative_to(ROOT)}  {r.id} — {r.title}" if r else "(none: ask the user)"
            )
        elif cmd == "start" and kind is ISSUE:
            if len(args) != 1:
                raise ValueError("start takes one IS-XXXX")
            path, others = start(records, args[0])
            print(path.relative_to(ROOT))
            if others:
                print(
                    f"also in progress: {', '.join(others)} (another session's?)", file=sys.stderr
                )
            if (ROOT / "refs").is_dir():
                print(
                    "reference-first: before designing engine changes, study 2-3 engines in refs/ "
                    "(see docs/project/references.md) and cite verified paths under ## References",
                    file=sys.stderr,
                )
            else:
                print(
                    "reference-first: refs/ is not populated; run `./scripts/fetch-refs.py` and "
                    "study 2-3 engines (docs/project/references.md) before designing engine changes",
                    file=sys.stderr,
                )
        elif cmd == "close" and kind is ISSUE:
            no_adr = option(args, "--no-adr")
            no_refs = option(args, "--no-refs")
            if len(args) != 1:
                raise ValueError("close takes one IS-XXXX [--no-adr REASON] [--no-refs REASON]")
            paths = working_paths()
            path = close(records + load(ADR), args[0], paths=paths, no_adr=no_adr, no_refs=no_refs)
            print(path.relative_to(ROOT))
            closed_rec = parse(ISSUE, path)
            suggestions = ROOT / "docs/project/suggestions.md"
            open_suggestions = (
                count_suggestions(suggestions.read_text(encoding="utf-8"))
                if suggestions.exists()
                else 0
            )
            all_records = load(ISSUE) + load(MILESTONE)
            for note in close_reminders(
                closed_rec,
                open_suggestions,
                paths,
                records=all_records,
                no_adr=no_adr,
                no_refs=no_refs,
            ):
                print(f"closeout: {note}", file=sys.stderr)
        elif cmd == "review" and kind is MILESTONE:
            if len(args) != 1:
                raise ValueError("review takes one MS-NNNN")
            path = review_milestone(load(ISSUE) + records, args[0])
            print(path.relative_to(ROOT))
            rec = parse(MILESTONE, path)
            suggestions = ROOT / "docs/project/suggestions.md"
            open_suggestions = (
                count_suggestions(suggestions.read_text(encoding="utf-8"))
                if suggestions.exists()
                else 0
            )
            missing = [s for s in ("## Outcome", "## Retrospective") if f"\n{s}\n" not in rec.body]
            if missing:
                print(
                    f"review: before user sign-off, add {' and '.join(missing)} to "
                    f"{path.relative_to(ROOT)}",
                    file=sys.stderr,
                )
            if open_suggestions:
                print(
                    f"review: suggestions box has {open_suggestions} open — triage before closing",
                    file=sys.stderr,
                )
            print(
                "review: audit the full milestone & nightly closeout for CI/test/tooling friction "
                "(retries, slow-test notes, broken reproducers, timeouts) and log via "
                "`scripts/records.py suggest` before triaging",
                file=sys.stderr,
            )
            print(
                "review: state an explicit MET / NOT MET verdict for every exit criterion in "
                "## Outcome",
                file=sys.stderr,
            )
            print(
                "review: run `cargo xtask health`, record before -> after structural delta in "
                "## Retrospective, and update docs/project/readiness-rubric.md",
                file=sys.stderr,
            )
            for note in review_notes():
                print(f"review: {note}", file=sys.stderr)
        elif cmd == "close" and kind is MILESTONE:
            if len(args) != 1:
                raise ValueError("close takes one MS-NNNN")
            path = close_milestone(load(ISSUE) + records, args[0])
            print(path.relative_to(ROOT))
            suggestions = ROOT / "docs/project/suggestions.md"
            open_suggestions = (
                count_suggestions(suggestions.read_text(encoding="utf-8"))
                if suggestions.exists()
                else 0
            )
            if open_suggestions:
                print(
                    f"closeout: suggestions box has {open_suggestions} open — triage at milestone close",
                    file=sys.stderr,
                )
            print(
                "closeout: verify docs/project/readiness-rubric.md scorecard reflects current "
                "`cargo xtask health` metrics and BARS ratings",
                file=sys.stderr,
            )
            print(
                "closeout: update docs/project/roadmap.md to move the milestone to Done; "
                "start the next milestone in a fresh session",
                file=sys.stderr,
            )
        elif cmd == "amend" and kind is ADR:
            raw_issue = option(args, "--issue")
            if not raw_issue or len(args) != 1:
                raise ValueError("amend takes ADR-NNNN --issue IS-XXXX[,...]")
            path = amend_adr(records, args[0], raw_issue, load(ISSUE))
            print(path.relative_to(ROOT))
        elif cmd == "next-id":
            remote_names = _remote_names_for_alloc(kind, records)
            print(next_id(kind, records, extra_names=remote_names))
        elif cmd == "new":
            options = {}
            if kind is ADR and "--proposed" in args:
                args.remove("--proposed")
                options["proposed"] = "1"
            for name in ("priority", "milestone", "depends", "split-from", "issue"):
                value = option(args, f"--{name}")
                if value is not None:
                    options[name] = value
            if options.get("milestone") and options["milestone"] not in {
                r.id for r in load(MILESTONE)
            }:
                raise ValueError(f"milestone {options['milestone']!r} does not exist")
            unknown = [a for a in args if a.startswith("-")]
            if unknown:
                raise ValueError(f"unknown option {unknown[0]!r}")
            if len(args) != 1:
                raise ValueError("new takes one TITLE")
            issues_records = load(ISSUE) if kind is ADR and options.get("issue") else None
            remote_names = _remote_names_for_alloc(kind, records)
            path = new(
                kind,
                records,
                args[0],
                options,
                issues_records=issues_records,
                extra_names=remote_names,
            )
            print(path.relative_to(ROOT))
            parent = options.get("split-from")
            if parent and {r.id: r.status for r in records}.get(parent) == "planned":
                print(
                    f"note: {parent} is planned; run `scripts/records.py issue start {parent}` "
                    f"before committing the split, whose subject ends ({parent})"
                )
        else:
            raise ValueError(f"unknown command {cmd!r}")
    except ValueError as e:
        print(f"records.py: {e}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
