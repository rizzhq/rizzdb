#!/usr/bin/env python3
"""The project's records: milestones (`MS-NNNN`, docs/milestones/), issues (`ISS-NNNN`,
docs/issues/) and decisions (`ADR-NNNN`, docs/adr/). One file per record, `NNNN-<slug>.md`, with
its state in a front matter; see the README of each directory.

Usage:
  scripts/records.py issue list [--milestone MS-NNNN|active] [--status S[,S]] [--priority P1]
                                [--all]
      Open issues (in progress, then planned) by priority and id; `--all` adds the done ones;
      `--milestone active` is the active milestone's.
  scripts/records.py issue next
      The issue to work on: the one in progress, else a planned P0 issue of any milestone or
      none, else the highest priority (then lowest id) planned issue of the active milestone;
      only an issue whose dependencies are done.
  scripts/records.py {milestone|adr} list [--status S[,S]] [--all]
  scripts/records.py {issue|milestone|adr} next-id
  scripts/records.py issue new TITLE --priority P1 [--milestone MS-NNNN] [--depends ISS-0044,...]
                     [--split-from ISS-0044]
  scripts/records.py {milestone|adr} new TITLE
      Write the record with the next free id and print its path.
  scripts/records.py issue start ISS-NNNN
      Set a planned issue `in-progress` (commit it with the first work); names any other issue
      already in progress, which another session may be working on.
  scripts/records.py issue close ISS-NNNN
      Set an open issue `done` with today's `closed: YYYY-MM-DD` (requires `## Outcome`).
  scripts/records.py check
      Every record parses and has allowed values, its heading and sections; ids are unique and
      match the file names; every reference in a front matter names a record of its kind that
      exists; every ADR that amends another is listed in that ADR's `amended-by`; at most one
      milestone is active; every entry of docs/suggestions.md's `## Open` has its form
      (`- YYYY-MM-DD (context): text`) and names only records that exist. Exit status 1 with
      the errors otherwise. Also: no open issue's `## Goal` is still the text `issue new`
      writes, and no commit of `origin/main..HEAD` (or HEAD alone) works on an issue (its
      subject ends `(ISS-NNNN)`) that is still `planned` (`issue start` it).
"""

from __future__ import annotations

import datetime
import re
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
NAME = re.compile(r"(\d{4})-[a-z0-9-]+\.md")
REF = re.compile(r"(ADR|ISS|MS)-(\d{4})")
PRIORITIES = ("P0", "P1", "P2", "P3")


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


ISSUE = Kind(
    "issue",
    "ISS",
    ROOT / "docs/issues",
    ("in-progress", "planned", "done"),
    {"milestone": "MS", "depends": "ISS", "split-from": "ISS", "adrs": "ADR"},
    {"done": "## Outcome", "*": "## Goal"},
)
ADR = Kind(
    "adr",
    "ADR",
    ROOT / "docs/adr",
    ("proposed", "accepted", "superseded", "deprecated"),
    {
        "superseded-by": "ADR",
        "superseded-in-part-by": "ADR",
        "amended-by": "ADR",
        "issues": "ISS",
    },
    {"*": "## Decision"},
)
MILESTONE = Kind(
    "milestone",
    "MS",
    ROOT / "docs/milestones",
    ("active", "planned", "done", "dropped"),
    {},
    {"done": "## Outcome", "dropped": "## Outcome", "*": "## Goal"},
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
        return [f"{p}-{n}" for p, n in REF.findall(self.fields.get(key, ""))]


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
    return [parse(kind, p) for p in sorted(d.glob("[0-9]*.md"))]


def load_all() -> list[Record]:
    return [r for k in KINDS.values() for r in load(k)]


def active_milestone(records: list[Record]) -> str | None:
    active = [r.id for r in records if r.kind is MILESTONE and r.status == "active"]
    return active[0] if active else None


def next_issue(records: list[Record]) -> Record | None:
    issues = [r for r in records if r.kind is ISSUE]
    started = sorted((r for r in issues if r.status == "in-progress"), key=lambda r: r.id)
    if started:
        return started[0]
    done = {r.id for r in issues if r.status == "done"}
    ms = active_milestone(records)
    ready = [
        r for r in issues
        if r.status == "planned" and all(d in done for d in r.refs("depends"))
        and (r.priority == "P0" or (ms and r.fields.get("milestone") == ms))
    ]
    return min(ready, key=lambda r: (r.priority, r.id), default=None)


def check(records: list[Record]) -> list[str]:
    errors = []
    seen: dict[str, Path] = {}
    for r in records:
        k = r.kind
        errs = list(r.errors)
        m = NAME.fullmatch(r.path.name)
        if not re.fullmatch(rf"{k.prefix}-\d{{4}}", r.id):
            errs.append(f"id {r.id!r} is not {k.prefix}-NNNN")
        elif not m:
            errs.append("the file name is not NNNN-<slug>.md")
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
        if k is MILESTONE and r.status == "active":
            for section in ("## Exit criteria", "## Protocol"):
                if f"\n{section}\n" not in r.body:
                    errs.append(f"an active milestone has no '{section}' section")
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
                if value.startswith("[") or len(r.refs(key)) != 1 or listed \
                        or not r.refs(key)[0].startswith(prefix):
                    errs.append(f"milestone is not one {prefix}-NNNN")
            elif listed or any(not x.startswith(prefix) for x in r.refs(key)):
                errs.append(f"{key} is not a list of {prefix}-NNNN ([] or [{prefix}-0001, ...])")
        if not r.body.lstrip().startswith(f"# {r.id} — "):
            errs.append(f"the heading is not '# {r.id} — <title>'")
        section = k.sections.get(r.status, k.sections["*"])
        if f"\n{section}\n" not in r.body:
            errs.append(f"no '{section}' section")
        errors += [f"{r.kind.directory.name}/{r.path.name}: {e}" for e in errs]
    active = [r.id for r in records if r.kind is MILESTONE and r.status == "active"]
    if len(active) > 1:
        errors.append(f"more than one active milestone: {', '.join(active)}")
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
                for target_id in (f"{p}-{n}" for p, n in REF.findall(seg) if p == "ADR"):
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
SUBJECT_ISSUE = re.compile(r"\((ISS-\d{4})\)\s*$")


def check_open_goals(records: list[Record]) -> list[str]:
    """An open issue's goal is written: `issue new`'s placeholder text is gone."""
    return [
        f"issues/{r.path.name}: the Goal is still the template's text"
        for r in records
        if r.kind is ISSUE and r.status != "done" and GOAL_TEMPLATE in r.body
    ]


def check_commits(records: list[Record], commits: list[tuple[str, list[str]]]) -> list[str]:
    """A commit that works on an issue (its subject ends `(ISS-NNNN)`) finds the issue started:
    `in-progress` or `done`, not `planned` (`issue start`, committed with the first work).
    `commits` holds each commit's subject and the paths it changes. A commit that changes
    nothing but issue files, this issue's among them, files or plans it: not work on it."""
    status = {r.id: r.status for r in records if r.kind is ISSUE}
    errors = []
    for subject, paths in commits:
        m = SUBJECT_ISSUE.search(subject)
        if not m or status.get(m.group(1)) != "planned":
            continue
        own = f"docs/issues/{m.group(1)[4:]}-"
        if any(p.startswith(own) for p in paths) and all(p.startswith("docs/issues/") for p in paths):
            continue
        errors.append(f"commit {subject!r} works on {m.group(1)}, which is planned: "
                      f"scripts/records.py issue start {m.group(1)}")
    return errors


def unpushed_commits() -> list[tuple[str, list[str]]]:
    """Subject and changed paths of each commit of `origin/main..HEAD`, or of HEAD alone where
    that range is empty or unknown (a shallow CI checkout); none outside a git checkout."""
    def git(*args: str) -> list[str] | None:
        p = subprocess.run(["git", "-C", str(ROOT), *args], capture_output=True, text=True,
                           check=False)
        return p.stdout.splitlines() if p.returncode == 0 else None
    shas = git("rev-list", "origin/main..HEAD") or git("rev-parse", "HEAD") or []
    commits = []
    for sha in shas:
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
    r.path.write_text(text.replace("\nstatus: planned\n", "\nstatus: in-progress\n", 1),
                      encoding="utf-8")
    others = [x.id for x in records if x.kind is ISSUE and x.status == "in-progress"]
    return r.path, others


def close(records: list[Record], rid: str, today: str | None = None) -> Path:
    """Sets an open issue `done` with `closed: YYYY-MM-DD`; requires an `## Outcome` section."""
    r = next((x for x in records if x.kind is ISSUE and x.id == rid), None)
    if r is None:
        raise ValueError(f"{rid} does not exist")
    if r.status == "done":
        raise ValueError(f"{rid} is already done")
    if "\n## Outcome\n" not in r.body:
        raise ValueError(f"{rid} has no '## Outcome' section")
    date = today or datetime.datetime.now(datetime.UTC).date().isoformat()
    text = r.path.read_text(encoding="utf-8")
    text = text.replace(f"\nstatus: {r.status}\n", "\nstatus: done\n", 1)
    if "closed" not in r.fields:
        text = text.replace("\n---\n", f"\nclosed: {date}\n---\n", 1)
    r.path.write_text(text, encoding="utf-8")
    return r.path


SUGGESTION = re.compile(r"- \d{4}-\d\d-\d\d \([^)]+\): \S")


def check_suggestions(text: str, ids: set[str]) -> list[str]:
    """The entries under `## Open` of the suggestion box: each starts `- YYYY-MM-DD (context): `,
    continues on lines indented by two spaces, and names only records that exist."""
    errors = []
    _, found, rest = text.partition("\n## Open\n")
    if not found:
        return ["suggestions.md: no '## Open' section"]
    for n, line in enumerate(rest.split("\n## ")[0].splitlines(), 1):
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


def next_id(records: list[Record]) -> int:
    return max((int(r.id[4:]) for r in records if r.id[4:].isdigit()), default=0) + 1


def table(records: list[Record]) -> str:
    if records and records[0].kind is ISSUE:
        st = ISSUE.statuses
        records = sorted(
            records,
            key=lambda r: (st.index(r.status) if r.status in st else 9, r.priority or "P9", r.id),
        )
        head = ("id", "status", "pri", "milestone", "depends")
        cols = [
            (r.id, r.status, r.priority or "-", r.fields.get("milestone", "-"), ",".join(r.refs("depends")))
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
                ",".join(r.refs("superseded-by") + r.refs("superseded-in-part-by") + r.refs("amended-by")),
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


def new(kind: Kind, records: list[Record], title: str, options: dict[str, str],
        directory: Path | None = None, today: str | None = None) -> Path:
    n = next_id(records)
    rid = f"{kind.prefix}-{n:04d}"
    title = title.replace('"', "'")
    date = today or datetime.datetime.now(datetime.UTC).date().isoformat()
    lines = ["---", f"id: {rid}", f'title: "{title}"']
    if kind is ISSUE:
        priority = options.get("priority", "")
        if priority not in PRIORITIES:
            raise ValueError(f"priority {priority!r} is not one of {', '.join(PRIORITIES)}")
        lines += ["status: planned", f"priority: {priority}"]
        if options.get("milestone"):
            lines.append(f"milestone: {options['milestone']}")
        depends = [f"{p}-{x}" for p, x in REF.findall(options.get("depends", ""))]
        lines.append("depends: " + ref_list(depends))
        if options.get("split-from"):
            lines.append(f"split-from: {options['split-from']}")
        lines += [f"created: {date}", "---", "", f"# {rid} — {title}", "", "## Goal", "",
                  "What is wrong or missing now, with the figure or case that shows it, and what",
                  "will be true when the issue closes.", ""]
    elif kind is MILESTONE:
        lines += ["status: planned", f"created: {date}", "---", "", f"# {rid} — {title}", "",
                  "## Goal", "", "Why this milestone, and what will be true at its end. Exit criteria",
                  "and a protocol are set with the user before it becomes active.", ""]
    else:
        lines += ["status: proposed", f"created: {date}", "---", "", f"# {rid} — {title}", ""]
        for section, text in [
            ("Context", "What problem forces a decision now? Which constraints apply?"),
            ("Decision", "The decision, stated so that an implementer can follow it."),
            ("Alternatives considered", "- **Option A:** why not."),
            ("Consequences", "What becomes easier, what becomes harder, what to revisit and when."),
        ]:
            lines += [f"## {section}", "", text, ""]
    path = (directory or kind.directory) / f"{n:04d}-{slug(title)}.md"
    path.write_text("\n".join(lines), encoding="utf-8")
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


def main(argv: list[str]) -> int:
    try:
        if argv[:1] == ["check"]:
            records = load_all()
            errors = check(records) + check_open_goals(records)
            errors += check_commits(records, unpushed_commits())
            suggestions = ROOT / "docs/suggestions.md"
            if suggestions.exists():
                errors += check_suggestions(suggestions.read_text(encoding="utf-8"),
                                            {r.id for r in records})
            for e in errors:
                print(e, file=sys.stderr)
            if errors:
                return 1
            print(f"records: {len(records)} ok")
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
                r for r in records
                if (everything or statuses or r.status not in CLOSED)
                and (not statuses or r.status in statuses.split(","))
                and (not priority or r.priority == priority)
                and (not milestone or r.fields.get("milestone") == milestone)
            ]
            print(table(chosen) if chosen else "(none)")
        elif cmd == "next" and kind is ISSUE:
            r = next_issue(load(ISSUE) + load(MILESTONE))
            print(f"{r.path.relative_to(ROOT)}  {r.id} — {r.title}" if r else "(none: ask the user)")
        elif cmd == "start" and kind is ISSUE:
            if len(args) != 1:
                raise ValueError("start takes one ISS-NNNN")
            path, others = start(records, args[0])
            print(path.relative_to(ROOT))
            if others:
                print(f"also in progress: {', '.join(others)} (another session's?)", file=sys.stderr)
        elif cmd == "close" and kind is ISSUE:
            if len(args) != 1:
                raise ValueError("close takes one ISS-NNNN")
            print(close(records, args[0]).relative_to(ROOT))
        elif cmd == "next-id":
            print(f"{kind.prefix}-{next_id(records):04d}")
        elif cmd == "new":
            options = {}
            for name in ("priority", "milestone", "depends", "split-from"):
                value = option(args, f"--{name}")
                if value is not None:
                    options[name] = value
            if options.get("milestone") and options["milestone"] not in {r.id for r in load(MILESTONE)}:
                raise ValueError(f"milestone {options['milestone']!r} does not exist")
            if len(args) != 1:
                raise ValueError("new takes one TITLE")
            print(new(kind, records, args[0], options).relative_to(ROOT))
        else:
            raise ValueError(f"unknown command {cmd!r}")
    except ValueError as e:
        print(f"records.py: {e}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
