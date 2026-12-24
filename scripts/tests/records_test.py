#!/usr/bin/env python3
"""Unit tests of `scripts/records.py` on records in a temporary directory: parsing, the checks
of issues, milestones and ADRs, references between them, ordering, the next issue, the next id
and new records. Run by
`scripts/check-scripts.py`; alone: `python3 scripts/tests/records_test.py [-v]`.
"""

from __future__ import annotations

import importlib.util
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("records", ROOT / "scripts/records.py")
assert spec is not None and spec.loader is not None
records = importlib.util.module_from_spec(spec)
sys.modules["records"] = records  # dataclasses resolve their module
spec.loader.exec_module(records)


def issue(
    n: int | str,
    status: str = "planned",
    priority: str = "P1",
    extra: str = "",
    section: str | None = None,
) -> str:
    section = section or ("## Outcome" if status == "done" else "## Goal")
    pri = f"priority: {priority}\n" if priority else ""
    code = f"{n:04d}" if isinstance(n, int) else n
    rid = f"IS-{code}"
    return (
        f'---\nid: {rid}\ntitle: "Issue {n}"\nstatus: {status}\n{pri}depends: []\n{extra}'
        f"---\n\n# {rid} — Issue {n}\n\n{section}\n\nText.\n"
    )


def milestone(
    n: int, status: str = "active", sections: str = "## Goal\n\n## Exit criteria\n\n## Protocol\n"
) -> str:
    rid = f"MS-{n:04d}"
    return (
        f'---\nid: {rid}\ntitle: "Milestone {n}"\nstatus: {status}\ncreated: 2026-12-03\n---\n\n'
        f"# {rid} — Milestone {n}\n\n{sections}"
    )


def adr(n: int, status: str = "accepted", extra: str = "") -> str:
    rid = f"ADR-{n:04d}"
    return (
        f'---\nid: {rid}\ntitle: "Decision {n}"\nstatus: {status}\ncreated: 2026-12-03\n'
        f"{extra}---\n\n# {rid} — Decision {n}\n\n## Decision\n\nText.\n"
    )


class RecordsTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        base = Path(self.tmp.name)
        self.issues, self.adrs, self.ms = base / "issues", base / "adr", base / "milestones"
        for d in (self.issues, self.adrs, self.ms):
            d.mkdir()

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def write(self, directory: Path, name: str, text: str) -> None:
        (directory / name).write_text(text, encoding="utf-8")

    def clear(self) -> None:
        for d in (self.issues, self.adrs, self.ms):
            for p in d.iterdir():
                p.unlink()

    def loaded(self) -> list:
        return (
            records.load(records.ISSUE, self.issues)
            + records.load(records.ADR, self.adrs)
            + records.load(records.MILESTONE, self.ms)
        )

    def errors(self) -> list[str]:
        return records.check(self.loaded())

    def test_sound_records_pass(self) -> None:
        self.write(self.issues, "README.md", "# Ignored\n")
        self.write(self.issues, "0001-a.md", issue(1, "done", priority=""))
        self.write(
            self.issues,
            "0002-b.md",
            issue(2, extra="milestone: MS-0001\nsplit-from: IS-0001\nadrs: [ADR-0001]\n"),
        )
        self.write(
            self.issues,
            "4k9m-base32.md",
            issue("4k9m", extra="milestone: MS-0001\nsplit-from: IS-0002\ncreated: 2026-12-08\n"),
        )
        self.write(self.ms, "0001-a.md", milestone(1))
        self.write(self.ms, "0002-b.md", milestone(2, "done", "## Goal\n\n## Outcome\n"))
        self.write(self.issues, "0003-c.md", issue(3, "in-progress", "P2"))
        self.write(
            self.adrs,
            "0001-a.md",
            adr(1, extra="amended-by: [ADR-0002]\nissues: [IS-0002, IS-4k9m]\n"),
        )
        self.write(self.adrs, "0002-b.md", adr(2, "superseded", "superseded-by: [ADR-0001]\n"))
        self.assertEqual(self.errors(), [])
        self.assertEqual(
            records.next_id(records.ADR, records.load(records.ADR, self.adrs)), "ADR-0003"
        )
        self.assertEqual(
            records.next_id(records.MILESTONE, records.load(records.MILESTONE, self.ms)), "MS-0003"
        )

    def test_each_fault_is_reported(self) -> None:
        i, a = self.issues, self.adrs
        cases = [
            (i, "0001-a.md", issue(2), "does not match the file name"),
            (i, "0001-a.md", issue(1).replace("IS-0001", "IS-1"), "is not IS-XXXX"),
            (i, "ilou-a.md", issue("ilou"), "is not IS-XXXX"),
            (i, "4K9M-a.md", issue("4K9M"), "is not IS-XXXX"),
            (a, "4k9m-a.md", adr(1).replace("ADR-0001", "ADR-4k9m"), "is not ADR-NNNN"),
            (self.ms, "4k9m-a.md", milestone(1).replace("MS-0001", "MS-4k9m"), "is not MS-NNNN"),
            (i, "0001-a.md", issue(1, "open"), "status 'open'"),
            (i, "0001-a.md", issue(1, priority="P4"), "priority 'P4'"),
            (i, "0001-a.md", issue(1, "done", priority="", section="## Goal"), "no '## Outcome'"),
            (i, "0001-a.md", issue(1, section="## Plan"), "no '## Goal'"),
            (i, "0001-a.md", issue(1, extra="split-from: IS-0007\n"), "IS-0007 does not exist"),
            (i, "0001-a.md", issue(1, extra="split-from: IS-4k9m\n"), "IS-4k9m does not exist"),
            (
                i,
                "0001-a.md",
                issue(1).replace("depends: []", "depends: [44]"),
                "depends is not a list",
            ),
            (
                i,
                "0001-a.md",
                issue(1, extra="adrs: [IS-0001]\n"),
                "adrs is not a list of ADR-NNNN",
            ),
            (i, "0001-a.md", issue(1, extra="milestone: MS-0009\n"), "MS-0009 does not exist"),
            (i, "0001-a.md", issue(1, extra="milestone: [MS-0001]\n"), "milestone is not"),
            (i, "0001-a.md", issue(1, extra="milestone: ADR-0001\n"), "milestone is not"),
            (self.ms, "0001-a.md", milestone(1, sections="## Goal\n"), "no '## Exit criteria'"),
            (self.ms, "0001-a.md", milestone(1, "done", "## Goal\n"), "no '## Outcome'"),
            (i, "0001-a.md", issue(1).replace("# IS-0001 —", "# Issue"), "the heading"),
            (i, "1-a.md", issue(1), "not XXXX-<slug>.md"),
            (i, "0001-a.md", "no front matter", "no front matter"),
            (a, "0001-a.md", adr(1, "superseded"), "superseded-by is set exactly"),
            (
                a,
                "0001-a.md",
                adr(1).replace("created: 2026-12-03", "created: soon"),
                "created is not a date",
            ),
            (a, "0001-a.md", adr(1, extra="amended-by: [ADR-0009]\n"), "ADR-0009 does not exist"),
            (a, "0001-a.md", adr(1).replace("## Decision", "## Choice"), "no '## Decision'"),
        ]
        for directory, name, text, expected in cases:
            with self.subTest(expected=expected):
                self.clear()
                self.write(directory, name, text)
                errors = self.errors()
                self.assertTrue(any(expected in e for e in errors), errors)

    def test_a_duplicate_id_is_reported(self) -> None:
        self.write(self.issues, "0001-a.md", issue(1))
        self.write(self.issues, "0001-b.md", issue(1))
        self.assertTrue(any("id IS-0001 is also 0001-a.md" in e for e in self.errors()))

    def test_one_milestone_is_active_or_in_review_at_most(self) -> None:
        self.write(self.ms, "0001-a.md", milestone(1, "active"))
        self.write(self.ms, "0002-b.md", milestone(2, "active"))
        self.assertTrue(any("more than one active/in-review milestone" in e for e in self.errors()))
        self.write(self.ms, "0002-b.md", milestone(2, "in-review"))
        self.assertTrue(any("more than one active/in-review milestone" in e for e in self.errors()))
        self.clear()
        self.write(self.ms, "0001-a.md", milestone(1, "in-review"))
        self.assertEqual(self.errors(), [])
        self.write(self.ms, "0001-a.md", milestone(1, "in-review", sections="## Goal\n"))
        self.assertTrue(
            any("an in-review milestone has no '## Exit criteria'" in e for e in self.errors())
        )

    def test_the_next_issue(self) -> None:
        self.write(self.ms, "0001-a.md", milestone(1))
        m = "milestone: MS-0001\n"
        self.write(self.issues, "0001-a.md", issue(1, "done", priority="", extra=m))
        self.write(
            self.issues, "0002-b.md", issue(2, "planned", "P1", extra=m + "split-from: IS-0004\n")
        )
        self.write(self.issues, "0003-c.md", issue(3, "planned", "P2", extra=m))
        self.write(
            self.issues,
            "0004-d.md",
            issue(4, "planned", "P1").replace("depends: []", "depends: [IS-0003]"),
        )
        self.write(
            self.issues,
            "0005-e.md",
            issue(5, "planned", "P1", extra=m).replace("depends: []", "depends: [IS-0003]"),
        )

        def nxt() -> str:
            return records.next_issue(self.loaded()).id

        # P1 before P2; another milestone's and blocked issues are not picked.
        self.assertEqual(nxt(), "IS-0002")
        (self.issues / "0002-b.md").write_text(issue(2, "done", priority="", extra=m))
        self.assertEqual(nxt(), "IS-0003")
        # A P0 issue of no milestone, or of another one, comes before the active milestone's.
        self.write(self.issues, "0006-f.md", issue(6, "planned", "P0"))
        self.write(
            self.issues, "0007-g.md", issue(7, "planned", "P0", extra="milestone: MS-0002\n")
        )
        self.assertEqual(nxt(), "IS-0006")
        (self.issues / "0006-f.md").write_text(issue(6, "done", priority=""))
        self.assertEqual(nxt(), "IS-0007")
        # An issue in progress comes first.
        (self.issues / "0004-d.md").write_text(issue(4, "in-progress", "P3"))
        self.assertEqual(nxt(), "IS-0004")

    def test_issue_order_prefers_older_created_date_for_base32_ids(self) -> None:
        self.write(self.ms, "0001-a.md", milestone(1))
        m = "milestone: MS-0001\n"
        self.write(
            self.issues,
            "zzzz-older.md",
            issue("zzzz", "planned", "P1", extra=m + "created: 2026-12-08\n"),
        )
        self.write(
            self.issues,
            "a000-newer.md",
            issue("a000", "planned", "P1", extra=m + "created: 2026-12-09\n"),
        )
        self.assertEqual(records.next_issue(self.loaded()).id, "IS-zzzz")
        rows = records.table(records.load(records.ISSUE, self.issues)).splitlines()[1:]
        self.assertEqual([r.split()[0] for r in rows], ["IS-zzzz", "IS-a000"])

    def test_the_issue_table_orders_by_status_priority_and_id(self) -> None:
        self.write(self.issues, "0001-a.md", issue(1, "done", priority=""))
        self.write(self.issues, "0002-b.md", issue(2, priority="P2"))
        self.write(self.issues, "0003-c.md", issue(3, priority="P1"))
        self.write(self.issues, "0004-d.md", issue(4, "in-progress", "P3"))
        rows = records.table(records.load(records.ISSUE, self.issues)).splitlines()[1:]
        self.assertEqual([r.split()[0] for r in rows], ["IS-0004", "IS-0003", "IS-0002", "IS-0001"])
        self.assertTrue(rows[0].endswith("Issue 4"))

    def test_new_records_take_the_next_id_and_check(self) -> None:
        self.write(self.issues, "0001-a.md", issue(1))
        # Deterministic RNG: skips all-digit "1234", skips existing "4k9m", accepts "7p2x".
        self.write(self.issues, "4k9m-taken.md", issue("4k9m"))
        chars = iter("12344k9m7p2x")
        path = records.new(
            records.ISSUE,
            records.load(records.ISSUE, self.issues),
            'The "block" cache',
            {
                "priority": "P1",
                "milestone": "MS-0001",
                "depends": "IS-0001, IS-4k9m",
                "split-from": "IS-4k9m",
            },
            self.issues,
            "2026-12-03",
            rng=lambda _alphabet: next(chars),
        )
        self.assertEqual(path.name, "7p2x-the-block-cache.md")
        self.assertIn("id: IS-7p2x\n", path.read_text(encoding="utf-8"))
        self.assertIn(
            "depends: [IS-0001, IS-4k9m]\nsplit-from: IS-4k9m", path.read_text(encoding="utf-8")
        )
        # Sequential ADR and milestone skip numbers already present on origin/main (extra_names).
        path = records.new(
            records.ADR,
            [],
            "Bound the cache",
            {},
            self.adrs,
            "2026-12-03",
            extra_names=["0002-remote.md"],
        )
        self.assertEqual(path.name, "0003-bound-the-cache.md")
        ms_path = records.new(records.MILESTONE, [], "Clients", {}, self.ms, "2026-12-03")
        self.assertEqual(ms_path.name, "0001-clients.md")
        self.assertEqual(self.errors(), [])
        with self.assertRaises(ValueError):
            records.new(records.ISSUE, [], "x", {"priority": "P4"}, self.issues)

    def test_new_issue_avoids_extra_names_and_is_base32_with_letter(self) -> None:
        rid = records.next_id(records.ISSUE, [], extra_names=["4k9m-remote.md"])
        self.assertRegex(rid, r"^IS-[0-9a-hjkmnp-tv-z]{4}$")
        self.assertFalse(rid[4:].isdigit())
        chars = iter("4k9m9x2v")
        rid2 = records.next_id(
            records.ISSUE, [], extra_names=["4k9m-remote.md"], rng=lambda _alphabet: next(chars)
        )
        self.assertEqual(rid2, "IS-9x2v")

    def test_the_suggestion_box_entries_have_their_form(self) -> None:
        box = "# Box\n\n```markdown\n- free form here\n```\n\n## Open\n\n"
        good = (
            box + "- 2026-12-04 (IS-0001): Text\n  that wraps.\n"
            "- 2026-12-08 (IS-4k9m): Base32 issue.\n- 2026-12-04 (user): More.\n"
        )
        self.assertEqual(records.check_suggestions(good, {"IS-0001", "IS-4k9m"}), [])
        self.assertEqual(len(records.check_suggestions(good, {"IS-0001"})), 1)  # IS-4k9m missing
        self.assertEqual(len(records.check_suggestions(good, set())), 2)
        for bad in (
            "- 2026-12-04: no context.\n",
            "- 04.12.2026 (x): date.\n",
            "- 2026-12-04 (x): fine.\nnot indented\n",
        ):
            self.assertEqual(len(records.check_suggestions(box + bad, set())), 1, bad)
        self.assertEqual(len(records.check_suggestions("# Box\n", set())), 1)

    def test_an_open_issue_has_its_goal_written(self) -> None:
        path = records.new(
            records.ISSUE, [], "Cache", {"priority": "P1"}, self.issues, "2026-12-03"
        )
        self.assertEqual(len(records.check_open_goals(self.loaded())), 1)
        code = path.name[:4]
        self.write(self.issues, path.name, issue(code))
        self.assertEqual(records.check_open_goals(self.loaded()), [])

    def test_a_commit_on_a_planned_issue_is_reported_and_start_fixes_it(self) -> None:
        self.write(self.issues, "0001-a.md", issue(1))
        self.write(self.issues, "4k9m-b.md", issue("4k9m"))
        self.write(self.issues, "0002-b.md", issue(2, "in-progress"))
        probe = ["scripts/bench/probe.py", "docs/records/issues/0001-a.md"]
        subjects = [
            ("Probe the job (IS-0001)", probe),
            ("Fix (IS-0002)", ["x.rs"]),
            ("Docs (IS-0001) only in text", ["x.rs"]),
            ("File it (IS-0001)", ["docs/records/issues/0001-a.md"]),
            (
                "Plan them (IS-0001)",
                ["docs/records/issues/0001-a.md", "docs/records/issues/0002-b.md"],
            ),
            ("A doc for it (IS-0001)", ["docs/x.md"]),
            ("File Base32 (IS-4k9m)", ["docs/records/issues/4k9m-b.md"]),
            ("Work Base32 (IS-4k9m)", ["crates/x.rs"]),
        ]
        reported = records.check_commits(self.loaded(), subjects)
        self.assertEqual(
            [e.split("'")[1] for e in reported],
            ["Probe the job (IS-0001)", "A doc for it (IS-0001)", "Work Base32 (IS-4k9m)"],
        )
        path, others = records.start(self.loaded(), "IS-0001")
        self.assertEqual(others, ["IS-0002"])
        self.assertIn("status: in-progress", path.read_text())
        records.start(self.loaded(), "IS-4k9m")
        self.assertEqual(records.check_commits(self.loaded(), subjects), [])
        self.assertEqual(self.errors(), [])
        with self.assertRaises(ValueError):
            records.start(self.loaded(), "IS-0001")

    def test_close_sets_done_and_closed_date_and_requires_outcome(self) -> None:
        self.write(self.issues, "0001-a.md", issue(1, "in-progress"))
        with self.assertRaises(ValueError):
            records.close(self.loaded(), "IS-0001", today="2026-12-06")
        self.write(
            self.issues,
            "0001-a.md",
            issue(1, "in-progress", section="## Goal\n\nText.\n\n## Outcome"),
        )
        path = records.close(self.loaded(), "IS-0001", today="2026-12-06")
        text = path.read_text(encoding="utf-8")
        self.assertIn("status: done\n", text)
        self.assertIn("closed: 2026-12-06\n", text)
        self.assertEqual(self.errors(), [])
        with self.assertRaises(ValueError):
            records.close(self.loaded(), "IS-0001", today="2026-12-06")

    def test_adr_amends_requires_back_link(self) -> None:
        self.write(self.adrs, "0001-a.md", adr(1))
        self.write(
            self.adrs,
            "0002-b.md",
            adr(2).replace("## Decision", "Related: amends ADR-0001.\n\n## Decision"),
        )
        self.assertTrue(any("amended by ADR-0002" in e for e in self.errors()), self.errors())
        self.write(self.adrs, "0001-a.md", adr(1, extra="amended-by: [ADR-0002]\n"))
        self.assertEqual(self.errors(), [])

    def test_add_suggestion_appends_and_counts_entries(self) -> None:
        box_path = Path(self.tmp.name) / "suggestions.md"
        box_path.write_text("# Suggestion box\n\n## Open\n\n", encoding="utf-8")
        self.assertEqual(records.count_suggestions(box_path.read_text(encoding="utf-8")), 0)
        line1 = records.add_suggestion(
            box_path, "IS-4k9m", "Slow test.\nNeeds a cap.", {"IS-4k9m"}, today="2026-12-07"
        )
        self.assertEqual(line1, "- 2026-12-07 (IS-4k9m): Slow test. Needs a cap.")
        records.add_suggestion(box_path, "user", "Second item.", {"IS-4k9m"}, today="2026-12-07")
        text = box_path.read_text(encoding="utf-8")
        self.assertEqual(records.count_suggestions(text), 2)
        self.assertEqual(records.check_suggestions(text, {"IS-4k9m"}), [])
        with self.assertRaises(ValueError):
            records.add_suggestion(
                box_path, "IS-9999", "Missing id.", {"IS-4k9m"}, today="2026-12-07"
            )
        with self.assertRaises(ValueError):
            records.add_suggestion(box_path, "bad)ctx", "Oops.", set(), today="2026-12-07")

    def test_adr_new_with_issue_links_both_front_matters(self) -> None:
        self.write(self.issues, "0001-a.md", issue(1))
        self.write(self.issues, "4k9m-b.md", issue("4k9m", extra="adrs: [ADR-0001]\n"))
        self.write(self.adrs, "0001-first.md", adr(1))
        path = records.new(
            records.ADR,
            records.load(records.ADR, self.adrs),
            "Second decision",
            {"issue": "IS-0001,IS-4k9m"},
            self.adrs,
            "2026-12-07",
            issues_records=records.load(records.ISSUE, self.issues),
        )
        self.assertIn("issues: [IS-0001, IS-4k9m]\n", path.read_text(encoding="utf-8"))
        self.assertIn("adrs: [ADR-0002]\n", (self.issues / "0001-a.md").read_text(encoding="utf-8"))
        self.assertIn(
            "adrs: [ADR-0001, ADR-0002]\n", (self.issues / "4k9m-b.md").read_text(encoding="utf-8")
        )
        # Linking again is a no-op.
        self.assertFalse(records.link_issue_adr(self.issues / "0001-a.md", "ADR-0002"))
        self.assertEqual(self.errors(), [])
        with self.assertRaises(ValueError):
            records.new(
                records.ADR,
                records.load(records.ADR, self.adrs),
                "Bad",
                {"issue": "IS-9999"},
                self.adrs,
                "2026-12-07",
                issues_records=records.load(records.ISSUE, self.issues),
            )

    def test_close_reminders_report_missing_adr_and_suggestions(self) -> None:
        self.write(self.issues, "0001-a.md", issue(1, "done", priority=""))
        rec = records.load(records.ISSUE, self.issues)[0]
        notes = records.close_reminders(rec, 2, ["crates/rizzdb-index/src/fts/disk.rs"])
        self.assertEqual(len(notes), 2)
        self.assertIn("fts/disk.rs", notes[0])
        self.assertIn("2 open", notes[1])
        self.assertIn("triage at milestone close", notes[1])
        self.write(
            self.issues, "0002-b.md", issue(2, "done", priority="", extra="adrs: [ADR-0001]\n")
        )
        rec2 = next(r for r in records.load(records.ISSUE, self.issues) if r.id == "IS-0002")
        notes2 = records.close_reminders(rec2, 5, ["Cargo.toml"])
        self.assertEqual(len(notes2), 1)
        self.assertIn("5 open", notes2[0])
        self.assertIn("triage at milestone close", notes2[0])
        self.assertNotIn("triage due", notes2[0])
        self.write(
            self.issues, "0003-c.md", issue(3, "done", priority="", extra="adrs: [ADR-0026]\n")
        )
        rec3 = next(r for r in records.load(records.ISSUE, self.issues) if r.id == "IS-0003")
        notes3 = records.close_reminders(rec3, 0, [])
        self.assertEqual(len(notes3), 2)
        self.assertIn("docs/user/reference/postgresql-compatibility.md", notes3[0])

    def test_unpushed_commits_handles_shallow_clones(self) -> None:
        base = Path(self.tmp.name)
        origin = base / "origin"
        origin.mkdir()

        def git(cwd: Path, *args: str) -> None:
            subprocess.run(["git", "-C", str(cwd), *args], check=True, capture_output=True)

        git(origin, "init", "-b", "main")
        git(origin, "config", "user.name", "Test")
        git(origin, "config", "user.email", "test@example.com")
        (origin / "README.md").write_text("hello\n", encoding="utf-8")
        git(origin, "add", "README.md")
        git(origin, "commit", "-m", "Initial commit")
        issue_path = origin / "docs/records/issues/qdjz-bug.md"
        issue_path.parent.mkdir(parents=True)
        issue_path.write_text(issue("qdjz"), encoding="utf-8")
        git(origin, "add", "docs/records/issues/qdjz-bug.md")
        git(origin, "commit", "-m", "File bug (IS-qdjz)")

        shallow1 = base / "shallow1"
        subprocess.run(
            ["git", "clone", "--depth=1", f"file://{origin}", str(shallow1)],
            check=True,
            capture_output=True,
        )
        # Depth-1 HEAD is a shallow boundary whose parent is missing: skipped rather than
        # diffing against the empty tree and falsely listing README.md as changed.
        self.assertEqual(records.unpushed_commits(shallow1), [])

        shallow2 = base / "shallow2"
        subprocess.run(
            ["git", "clone", "--depth=2", f"file://{origin}", str(shallow2)],
            check=True,
            capture_output=True,
        )
        commits = records.unpushed_commits(shallow2)
        self.assertEqual(commits, [("File bug (IS-qdjz)", ["docs/records/issues/qdjz-bug.md"])])
        self.write(self.issues, "qdjz-bug.md", issue("qdjz"))
        self.assertEqual(records.check_commits(self.loaded(), commits), [])

    def test_adr_new_defaults_accepted_and_placeholders_are_checked(self) -> None:
        self.write(self.issues, "4k9m-a.md", issue("4k9m"))
        accepted = records.new(
            records.ADR,
            [],
            "Use thing",
            {"issue": "IS-4k9m"},
            self.adrs,
            "2026-12-09",
            issues_records=records.load(records.ISSUE, self.issues),
        )
        self.assertIn("status: accepted\n", accepted.read_text(encoding="utf-8"))
        self.assertEqual(len(records.check_adr_placeholders(self.loaded())), 1)

        proposed = records.new(
            records.ADR,
            records.load(records.ADR, self.adrs),
            "Draft idea",
            {"proposed": "1"},
            self.adrs,
            "2026-12-09",
        )
        self.assertIn("status: proposed\n", proposed.read_text(encoding="utf-8"))
        self.assertEqual(len(records.check_adr_placeholders(self.loaded())), 2)

        for p in (accepted, proposed):
            text = p.read_text(encoding="utf-8")
            for ph in records.ADR_PLACEHOLDERS:
                text = text.replace(ph, "Real content.")
            p.write_text(text, encoding="utf-8")
        self.assertEqual(records.check_adr_placeholders(self.loaded()), [])

    def test_a_proposed_adr_reserves_its_number_while_its_issue_is_open(self) -> None:
        self.write(self.issues, "7p2c-b.md", issue("7p2c"))
        path = self.issues / "7p2c-b.md"
        reserved = records.new(
            records.ADR,
            [],
            "Later decision",
            {"issue": "IS-7p2c", "proposed": "1"},
            self.adrs,
            "2026-12-09",
            issues_records=records.load(records.ISSUE, self.issues),
        )
        self.assertIn("status: proposed\n", reserved.read_text(encoding="utf-8"))
        self.assertEqual(records.check_adr_placeholders(self.loaded()), [])
        text = path.read_text(encoding="utf-8")
        path.write_text(text.replace("status: planned", "status: done", 1), encoding="utf-8")
        self.assertEqual(len(records.check_adr_placeholders(self.loaded())), 1)

    def test_amend_adr_appends_section_and_cross_links(self) -> None:
        self.write(self.issues, "4k9m-a.md", issue("4k9m"))
        self.write(self.issues, "7p2c-b.md", issue("7p2c"))
        self.write(self.adrs, "0001-a.md", adr(1))
        path = records.amend_adr(
            records.load(records.ADR, self.adrs),
            "ADR-0001",
            "IS-4k9m",
            records.load(records.ISSUE, self.issues),
            today="2026-12-09",
        )
        text = path.read_text(encoding="utf-8")
        self.assertIn("issues: [IS-4k9m]\n", text)
        self.assertIn("## Amendments\n\n### 2026-12-09, IS-4k9m\n", text)
        self.assertIn("adrs: [ADR-0001]\n", (self.issues / "4k9m-a.md").read_text(encoding="utf-8"))
        self.assertEqual(len(records.check_adr_placeholders(self.loaded())), 1)

        # Second amendment reuses existing `## Amendments` heading rather than duplicating it.
        records.amend_adr(
            records.load(records.ADR, self.adrs),
            "ADR-0001",
            "IS-7p2c",
            records.load(records.ISSUE, self.issues),
            today="2026-12-10",
        )
        text2 = path.read_text(encoding="utf-8")
        self.assertEqual(text2.count("## Amendments"), 1)
        self.assertIn("issues: [IS-4k9m, IS-7p2c]\n", text2)
        self.assertIn("### 2026-12-10, IS-7p2c\n", text2)
        self.assertIn("adrs: [ADR-0001]\n", (self.issues / "7p2c-b.md").read_text(encoding="utf-8"))

        # Older ADRs with `## Amendments (ADR audit, ...)` also reuse their heading.
        self.write(
            self.adrs,
            "0002-old.md",
            adr(2) + "\n## Amendments (ADR audit, 2026-11-26)\n\n- Old note.\n",
        )
        old_path = records.amend_adr(
            records.load(records.ADR, self.adrs),
            "ADR-0002",
            "IS-4k9m",
            records.load(records.ISSUE, self.issues),
            today="2026-12-11",
        )
        self.assertEqual(old_path.read_text(encoding="utf-8").count("## Amendments"), 1)

    def test_milestone_notes_detects_ready_active_in_review_and_done_planned(self) -> None:
        self.write(self.ms, "0001-act.md", milestone(1, "active"))
        self.write(self.ms, "0002-plan.md", milestone(2, "planned", sections="## Goal"))
        self.write(
            self.issues,
            "0001-a.md",
            issue(1, "done", priority="", extra="milestone: MS-0001\n", section="## Outcome"),
        )
        self.write(
            self.issues,
            "0002-b.md",
            issue(2, "done", priority="", extra="milestone: MS-0002\n", section="## Outcome"),
        )
        notes = records.milestone_notes(self.loaded())
        self.assertEqual(len(notes), 2)
        self.assertTrue(
            any(
                "active milestone MS-0001 has 0 open issues" in n
                and "milestone review MS-0001" in n
                for n in notes
            )
        )
        self.assertTrue(any("planned milestone MS-0002 has all 1 issues done" in n for n in notes))

        # Adding an open issue to MS-0001 clears its ready-to-review note.
        self.write(self.issues, "0003-c.md", issue(3, "planned", extra="milestone: MS-0001\n"))
        notes2 = records.milestone_notes(self.loaded())
        self.assertEqual(len(notes2), 1)
        self.assertIn("MS-0002", notes2[0])

        # An in-review milestone warns if open issues remain, else notes awaiting sign-off.
        self.write(self.ms, "0001-act.md", milestone(1, "in-review"))
        notes3 = records.milestone_notes(self.loaded())
        self.assertTrue(
            any("in-review milestone MS-0001 still has 1 open issue(s)" in n for n in notes3)
        )
        self.write(
            self.issues,
            "0003-c.md",
            issue(3, "done", priority="", extra="milestone: MS-0001\n", section="## Outcome"),
        )
        notes4 = records.milestone_notes(self.loaded())
        self.assertTrue(
            any(
                "in-review milestone MS-0001 awaits closeout gate & user sign-off" in n
                for n in notes4
            )
        )

    def test_milestone_review_and_close_lifecycle(self) -> None:
        self.write(self.ms, "0001-a.md", milestone(1, "active"))
        self.write(
            self.issues, "0001-a.md", issue(1, "planned", "P1", extra="milestone: MS-0001\n")
        )
        # Cannot enter review while issues remain open.
        with self.assertRaises(ValueError):
            records.review_milestone(self.loaded(), "MS-0001")
        self.write(
            self.issues,
            "0001-a.md",
            issue(1, "done", priority="", extra="milestone: MS-0001\n", section="## Outcome"),
        )
        path = records.review_milestone(self.loaded(), "MS-0001")
        self.assertIn("status: in-review\n", path.read_text(encoding="utf-8"))
        self.assertEqual(self.errors(), [])
        # Cannot re-enter review once already in-review.
        with self.assertRaises(ValueError):
            records.review_milestone(self.loaded(), "MS-0001")
        # While in-review, issue next skips planned milestone issues, but still surfaces P0s.
        self.write(
            self.issues, "0002-b.md", issue(2, "planned", "P1", extra="milestone: MS-0001\n")
        )
        self.assertIsNone(records.next_issue(self.loaded()))
        self.write(
            self.issues, "0003-p0.md", issue(3, "planned", "P0", extra="milestone: MS-0001\n")
        )
        self.assertEqual(records.next_issue(self.loaded()).id, "IS-0003")
        # Close requires 0 open issues and ## Outcome.
        with self.assertRaises(ValueError):
            records.close_milestone(self.loaded(), "MS-0001", today="2026-12-10")
        for n, slug in ((2, "b"), (3, "p0")):
            self.write(
                self.issues,
                f"000{n}-{slug}.md",
                issue(n, "done", priority="", extra="milestone: MS-0001\n", section="## Outcome"),
            )
        with self.assertRaises(ValueError):
            records.close_milestone(self.loaded(), "MS-0001", today="2026-12-10")
        self.write(
            self.ms,
            "0001-a.md",
            milestone(
                1,
                "in-review",
                sections="## Goal\n\n## Exit criteria\n\n## Protocol\n\n## Outcome\n\nDone.\n",
            ),
        )
        closed_path = records.close_milestone(self.loaded(), "MS-0001", today="2026-12-10")
        closed_text = closed_path.read_text(encoding="utf-8")
        self.assertIn("status: done\n", closed_text)
        self.assertIn("closed: 2026-12-10\n", closed_text)
        self.assertEqual(self.errors(), [])
        with self.assertRaises(ValueError):
            records.close_milestone(self.loaded(), "MS-0001", today="2026-12-10")

    def test_working_paths_ignores_pushed_head_and_structural_hints_match_dirs(self) -> None:
        base = Path(self.tmp.name)
        origin = base / "origin_wp"
        clone = base / "clone_wp"
        origin.mkdir()

        def git(cwd: Path, *args: str) -> None:
            subprocess.run(["git", "-C", str(cwd), *args], check=True, capture_output=True)

        git(origin, "init", "-b", "main")
        git(origin, "config", "user.name", "Test")
        git(origin, "config", "user.email", "test@example.com")
        (origin / "Cargo.toml").write_text("[workspace]\n", encoding="utf-8")
        git(origin, "add", "Cargo.toml")
        git(origin, "commit", "-m", "Touch Cargo.toml")
        subprocess.run(
            ["git", "clone", f"file://{origin}", str(clone)], check=True, capture_output=True
        )
        # No unpushed commits and clean working tree -> must NOT report pushed HEAD's Cargo.toml.
        self.assertEqual(records.working_paths(clone), [])
        # Uncommitted change IS reported.
        (clone / "README.md").write_text("hi\n", encoding="utf-8")
        self.assertEqual(records.working_paths(clone), ["README.md"])

        self.assertTrue(records._is_structural_path("crates/rizzdb/src/lib.rs"))
        self.assertTrue(records._is_structural_path("crates/rizzdb-query/src/sql/plan.rs"))
        self.assertTrue(records._is_structural_path(".github/workflows/ci.yml"))
        self.assertFalse(records._is_structural_path("docs/records/issues/4k9m-a.md"))

    def test_help_and_flag_like_titles_never_create_files(self) -> None:
        before = set(self.ms.iterdir())
        with self.assertRaises(ValueError):
            records.new(records.MILESTONE, [], "--help", {}, directory=self.ms)
        with self.assertRaises(ValueError):
            records.new(records.MILESTONE, [], "   ", {}, directory=self.ms)
        self.assertEqual(set(self.ms.iterdir()), before)

        for argv in (
            ["--help"],
            ["-h"],
            ["milestone", "--help"],
            ["milestone", "new", "--help"],
            ["issue", "new", "-h"],
            ["suggest", "--help"],
        ):
            self.assertEqual(records.main(argv), 0, argv)
        # Unknown flag on `new` exits with error 2 and creates nothing.
        self.assertEqual(records.main(["milestone", "new", "--bogus"]), 2)
        self.assertEqual(set(self.ms.iterdir()), before)
        # `suggest` text containing "--help" as its message body is not hijacked as help.
        self.assertFalse(records._wants_help(["suggest", "IS-0001", "mentions --help in text"]))

    def test_review_triage_detection_and_list_cli(self) -> None:
        rev_dir = Path(self.tmp.name) / "reviews"
        rev_dir.mkdir()
        (rev_dir / "README.md").write_text("# Reviews\n", encoding="utf-8")
        (rev_dir / "template.md").write_text("---\nstatus: bogus\n---\n", encoding="utf-8")
        (rev_dir / "2026-12-10-triaged.md").write_text(
            "---\n"
            "date: 2026-12-10\n"
            "reviewer: astra\n"
            "commit: deadbeef\n"
            "status: triaged\n"
            "---\n\n"
            "# Review\n\n## Triage\n\n- Fixed in MS-0001.\n",
            encoding="utf-8",
        )
        (rev_dir / "2026-12-11-fenced.md").write_text(
            "# Review without front matter\n\n```markdown\n## Triage\n```\n",
            encoding="utf-8",
        )
        (rev_dir / "2026-12-12-open.md").write_text(
            "---\n"
            "date: 2026-12-12\n"
            "reviewer: claude\n"
            "status: open               # open | triaged\n"
            "---\n\n"
            "# Review\n\nFindings without triage.\n",
            encoding="utf-8",
        )

        loaded = records.load_reviews(rev_dir)
        self.assertEqual(
            [(r.path.name, r.status, r.reviewer, r.commit) for r in loaded],
            [
                ("2026-12-10-triaged.md", "triaged", "astra", "deadbeef"),
                ("2026-12-11-fenced.md", "open", "fenced", "-"),
                ("2026-12-12-open.md", "open", "claude", "-"),
            ],
        )
        self.assertEqual(records.check_reviews(rev_dir), [])
        notes = records.review_notes(rev_dir)
        self.assertEqual(len(notes), 1)
        self.assertIn("2 open review(s)", notes[0])
        self.assertIn("2026-12-11-fenced.md", notes[0])
        self.assertIn("2026-12-12-open.md", notes[0])

        # Consistency checks catch status <-> ## Triage drift and invalid status.
        (rev_dir / "2026-12-13-bad.md").write_text(
            "---\ndate: 2026-12-13\nreviewer: x\nstatus: triaged\n---\n\nNo triage yet.\n",
            encoding="utf-8",
        )
        (rev_dir / "2026-12-14-stale.md").write_text(
            "---\ndate: 2026-12-14\nreviewer: y\nstatus: open\n---\n\n## Triage\n\n- Done.\n",
            encoding="utf-8",
        )
        errs = records.check_reviews(rev_dir)
        self.assertTrue(any("without a '## Triage'" in e for e in errs), errs)
        self.assertTrue(any("still 'open'" in e for e in errs), errs)

        formatted = records.format_reviews(loaded, root=Path(self.tmp.name))
        self.assertIn("triaged  2026-12-10  astra", formatted)
        self.assertIn("open     2026-12-12  claude", formatted)
        self.assertEqual(records.format_reviews([]), "(none)")

        self.assertEqual(records.main(["review", "--help"]), 0)
        self.assertEqual(records.main(["review", "list"]), 0)
        self.assertEqual(
            records.main(["review", "list", "--status", "triaged", "--reviewer", "astra"]), 0
        )
        self.assertEqual(records.main(["review", "list", "--status", "bogus"]), 2)
        self.assertEqual(records.main(["review", "bogus"]), 2)

    def test_close_enforces_adr_or_no_adr_on_structural_paths(self) -> None:
        self.write(self.adrs, "0001-a.md", adr(1))
        self.write(
            self.issues,
            "4k9m-a.md",
            issue("4k9m", "in-progress", section="## Outcome\n\nDone.\n"),
        )
        # Non-structural paths still close without an ADR or --no-adr.
        p = records.close(
            self.loaded(),
            "IS-4k9m",
            today="2026-12-19",
            paths=["scripts/records.py", "docs/internals/testing.md"],
        )
        self.assertIn("status: done\n", p.read_text(encoding="utf-8"))

        # Structural paths without linked ADR fail unless --no-adr "<reason>" is supplied.
        self.write(
            self.issues,
            "7p2c-b.md",
            issue("7p2c", "in-progress", section="## Outcome\n\nDone.\n"),
        )
        with self.assertRaises(ValueError) as cm:
            records.close(
                self.loaded(),
                "IS-7p2c",
                today="2026-12-19",
                paths=["crates/rizzdb-query/src/sql/mod.rs"],
            )
        self.assertIn("--no-adr", str(cm.exception))
        self.assertIn("crates/rizzdb-query/src/sql/mod.rs", str(cm.exception))

        # Blank --no-adr reason is rejected.
        with self.assertRaises(ValueError):
            records.close(
                self.loaded(),
                "IS-7p2c",
                today="2026-12-19",
                paths=["crates/rizzdb-query/src/sql/mod.rs"],
                no_adr="   ",
            )

        # Explicit --no-adr reason succeeds and is echoed in close_reminders.
        p2 = records.close(
            self.loaded(),
            "IS-7p2c",
            today="2026-12-19",
            paths=["crates/rizzdb-query/src/sql/mod.rs"],
            no_adr="local bug fix within existing SQL contract",
            no_refs="trivial local bug fix",
        )
        self.assertIn("status: done\n", p2.read_text(encoding="utf-8"))
        notes = records.close_reminders(
            records.parse(records.ISSUE, p2),
            0,
            paths=["crates/rizzdb-query/src/sql/mod.rs"],
            no_adr="local bug fix within existing SQL contract",
            no_refs="trivial local bug fix",
        )
        self.assertTrue(
            any("ADR check acknowledged (--no-adr): local bug fix" in n for n in notes), notes
        )
        self.assertTrue(
            any(
                "Reference check acknowledged (--no-refs): trivial local bug fix" in n
                for n in notes
            ),
            notes,
        )

        # Linked ADR closes structural paths without --no-adr.
        self.write(
            self.issues,
            "9x3z-c.md",
            issue(
                "9x3z",
                "in-progress",
                extra="adrs: [ADR-0001]\n",
                section="## Outcome\n\nDone.\n",
            ),
        )
        p3 = records.close(
            self.loaded(),
            "IS-9x3z",
            today="2026-12-19",
            paths=["crates/rizzdb/src/lib.rs"],
        )
        self.assertIn("status: done\n", p3.read_text(encoding="utf-8"))

    def test_close_enforces_refs_and_verifies_local_paths(self) -> None:
        refs_root = Path(self.tmp.name) / "refs"
        (refs_root / "duckdb/src/optimizer").mkdir(parents=True)
        (refs_root / "duckdb/src/optimizer/late_materialization.cpp").write_text(
            "// ok\n", encoding="utf-8"
        )

        # Citation extractor ignores code fences and strips trailing punctuation.
        sample = (
            "Studied `refs/duckdb/src/optimizer/late_materialization.cpp`::Run and "
            "refs/postgres/src/backend/access/heap/README.HOT.\n"
            "```markdown\nrefs/fake/inside_fence.rs\n```\n"
        )
        self.assertEqual(
            records.extract_ref_citations(sample),
            [
                ("duckdb", "src/optimizer/late_materialization.cpp"),
                ("postgres", "src/backend/access/heap/README.HOT"),
            ],
        )

        # Engine src change without refs/ citation or --no-refs fails.
        self.write(
            self.issues,
            "4k9m-a.md",
            issue("4k9m", "in-progress", section="## Outcome\n\nDone.\n"),
        )
        with self.assertRaises(ValueError) as cm:
            records.close(
                self.loaded(),
                "IS-4k9m",
                today="2026-12-24",
                paths=["crates/rizzdb-exec/src/select.rs"],
                refs_root=refs_root,
            )
        self.assertIn("--no-refs", str(cm.exception))
        self.assertIn("crates/rizzdb-exec/src/select.rs", str(cm.exception))

        # Blank --no-refs is rejected.
        with self.assertRaises(ValueError):
            records.close(
                self.loaded(),
                "IS-4k9m",
                today="2026-12-24",
                paths=["crates/rizzdb-exec/src/select.rs"],
                no_refs="   ",
                refs_root=refs_root,
            )

        # Verified refs/ citation in issue closes cleanly; uncloned repo citations are allowed.
        self.write(
            self.issues,
            "4k9m-a.md",
            issue(
                "4k9m",
                "in-progress",
                section=(
                    "## References\n\n"
                    "- `refs/duckdb/src/optimizer/late_materialization.cpp`\n"
                    "- `refs/uncloned/src/foo.rs`\n\n"
                    "## Outcome\n\nDone.\n"
                ),
            ),
        )
        self.assertEqual(records.check_ref_citations(self.loaded(), refs_root=refs_root), [])
        p = records.close(
            self.loaded(),
            "IS-4k9m",
            today="2026-12-24",
            paths=["crates/rizzdb-exec/src/select.rs"],
            refs_root=refs_root,
        )
        self.assertIn("status: done\n", p.read_text(encoding="utf-8"))

        # Citation in a linked ADR also satisfies the reference gate.
        self.write(
            self.adrs,
            "0001-a.md",
            adr(1) + "\n## References\n\n- `refs/duckdb/src/optimizer/late_materialization.cpp`\n",
        )
        self.write(
            self.issues,
            "7p2c-b.md",
            issue(
                "7p2c",
                "in-progress",
                extra="adrs: [ADR-0001]\n",
                section="## Outcome\n\nDone.\n",
            ),
        )
        p2 = records.close(
            self.loaded(),
            "IS-7p2c",
            today="2026-12-24",
            paths=["crates/rizzdb-txn/src/txn/write.rs"],
            refs_root=refs_root,
        )
        self.assertIn("status: done\n", p2.read_text(encoding="utf-8"))

        # Broken path inside a locally cloned repo fails both check_ref_citations and close.
        self.write(
            self.issues,
            "9x3z-c.md",
            issue(
                "9x3z",
                "in-progress",
                section=(
                    "## References\n\n- `refs/duckdb/src/does_not_exist.cpp`\n\n"
                    "## Outcome\n\nDone.\n"
                ),
            ),
        )
        errs = records.check_ref_citations(self.loaded(), refs_root=refs_root)
        self.assertEqual(len(errs), 1)
        self.assertIn("refs/duckdb/src/does_not_exist.cpp", errs[0])
        with self.assertRaises(ValueError) as cm2:
            records.close(
                self.loaded(),
                "IS-9x3z",
                today="2026-12-24",
                paths=["crates/rizzdb-exec/src/select.rs"],
                refs_root=refs_root,
            )
        self.assertIn("does_not_exist.cpp", str(cm2.exception))


if __name__ == "__main__":
    unittest.main()
