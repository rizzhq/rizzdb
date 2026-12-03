#!/usr/bin/env python3
"""The project's records: decisions (`ADR-NNNN`, docs/adr/) and issues (`ISS-NNNN`,
docs/issues/). One file per record, `NNNN-<slug>.md`, with its state in a front matter; see
docs/adr/README.md and docs/issues/README.md. Milestones are declared in docs/roadmap.md, as
headings "### `key` — ..." or items "- `key` — ...".

Usage:
  scripts/records.py issue list [--milestone M] [--status S[,S]] [--priority P1] [--all]
      Open issues (in progress, then planned) by priority and id; `--all` adds the done ones.
  scripts/records.py adr list [--status S[,S]]
  scripts/records.py {issue|adr} next-id
  scripts/records.py issue new TITLE --priority P1 [--milestone M] [--depends ISS-0044,...]
                     [--split-from ISS-0044]
  scripts/records.py adr new TITLE
      Write the record with the next free id and print its path.
  scripts/records.py check
      Every record parses and has allowed values, its heading and sections; ids are unique and
      match the file names; every reference in a front matter names a record that exists, and
      every milestone is declared in the roadmap. Exit status 1 with the errors otherwise.
"""

from __future__ import annotations

import datetime
import re
import sys
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ROADMAP = ROOT / "docs/roadmap.md"
NAME = re.compile(r"(\d{4})-[a-z0-9-]+\.md")
REF = re.compile(r"(ADR|ISS)-(\d{4})")
PRIORITIES = ("P1", "P2", "P3")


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
    {"depends": "ISS", "split-from": "ISS", "adrs": "ADR"},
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
KINDS = {"issue": ISSUE, "adr": ADR}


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


def milestones(roadmap: Path = ROADMAP) -> set[str]:
    """The milestone keys the roadmap declares."""
    text = roadmap.read_text(encoding="utf-8") if roadmap.exists() else ""
    return set(re.findall(r"^(?:### |- )`([a-z0-9-]+)` — ", text, re.MULTILINE))


def check(records: list[Record], declared: set[str]) -> list[str]:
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
        if k is ISSUE:
            if r.status != "done" and r.priority not in PRIORITIES:
                errs.append(f"priority {r.priority!r} is not one of {', '.join(PRIORITIES)}")
            ms = r.fields.get("milestone")
            if ms is not None and ms not in declared:
                errs.append(f"milestone {ms!r} is not declared in docs/roadmap.md")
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
            if listed or any(not x.startswith(prefix) for x in r.refs(key)):
                errs.append(f"{key} is not a list of {prefix}-NNNN ([] or [{prefix}-0001, ...])")
        if not r.body.lstrip().startswith(f"# {r.id} — "):
            errs.append(f"the heading is not '# {r.id} — <title>'")
        section = k.sections.get(r.status, k.sections["*"])
        if f"\n{section}\n" not in r.body:
            errs.append(f"no '{section}' section")
        errors += [f"{r.kind.directory.name}/{r.path.name}: {e}" for e in errs]
    for r in records:
        for key in r.kind.refs:
            for ref in r.refs(key):
                if ref not in seen:
                    errors.append(f"{r.kind.directory.name}/{r.path.name}: {ref} does not exist")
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
            records = load(ISSUE) + load(ADR)
            errors = check(records, milestones())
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
            closed = {"done", "superseded", "deprecated"}
            chosen = [
                r for r in records
                if (everything or statuses or r.status not in closed)
                and (not statuses or r.status in statuses.split(","))
                and (not priority or r.priority == priority)
                and (not milestone or r.fields.get("milestone") == milestone)
            ]
            print(table(chosen) if chosen else "(none)")
        elif cmd == "next-id":
            print(f"{kind.prefix}-{next_id(records):04d}")
        elif cmd == "new":
            options = {}
            for name in ("priority", "milestone", "depends", "split-from"):
                value = option(args, f"--{name}")
                if value is not None:
                    options[name] = value
            if options.get("milestone") and options["milestone"] not in milestones():
                raise ValueError(f"milestone {options['milestone']!r} is not declared in docs/roadmap.md")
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
