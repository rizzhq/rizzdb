# Independent reviews

Independent project reviews by a fresh agent live here as `YYYY-MM-DD-<reviewer>.md` (starting from
[template.md](template.md)) with an optional companion directory `YYYY-MM-DD-<reviewer>/` for
reproduction scripts and evidence. Reviews before 2026-12-03 are in
[archive/reviews/](../archive/reviews/).

## Front matter

```yaml
---
date: 2026-12-12
reviewer: astra
commit: 8ac3a76e
status: open               # open | triaged
scope: "transactions, recovery, release"
---
```

## Process (lean)

1. **Independence:** Do not read existing reviews (`docs/reviews/` or `docs/archive/reviews/`) when
   writing a new one unless explicitly asked.
2. **When:** Run on demand after major milestones or before a pilot/release. Per-issue code reviews
   for concurrency, durability, or recovery stay internal ([process](../development-process.md#work))
   and are not filed here.
3. **What the reviewer produces:**
   - The report (`YYYY-MM-DD-<reviewer>.md`, using [template.md](template.md) with `status: open`)
     including a short `## Findings` table (one row per finding) so triage takes minutes.
   - A reviewer run as a subagent writes its report straight to `docs/reviews/` (the working
     tree), not to a scratch directory it may not be allowed to write.
   - **Reproduction & artifacts (`YYYY-MM-DD-<reviewer>/`):** Put any self-contained probe or
     reproducer script (`*.py` / `*.sql` — never `*.sh`, which `scripts/check-scripts.py` rejects),
     optional per-area markdown write-ups (`AREA-*.md`), compact JSON/text outputs, and inputs in a
     companion directory matching the report name (e.g. `docs/reviews/2026-12-12-astra/`), and
     include the exact run command in `## Reproduction`. Keep temporary DB directories and build
     outputs in `/tmp` (never commit binaries, data dirs, or large logs) and clean up any spawned
     servers on exit. These artifacts stay as frozen point-in-time evidence (exempt from
     `scripts/check-scripts.py` lints); permanent regression tests belong in `crates/*/tests/` or
     `scripts/verify-pg-compat.py` once triaged.
   - A `P0` issue (`scripts/records.py issue new ... --priority P0`) for every confirmed
     data-safety, isolation, or liveness defect.
   - Any process or tooling friction in [docs/suggestions.md](../suggestions.md)
     (`scripts/records.py suggest`).
4. **One-shot triage:** Triage an `open` review in a single commit by setting `status: triaged` in
   its front matter and appending `## Triage` at the bottom mapping every finding to its
   disposition (`ISS-XXXX`, `MS-NNNN`, `accepted risk` with reason, or `dropped` with reason).
   `scripts/records.py review list [--status open|triaged] [--reviewer NAME]` lists and filters
   reviews, and `scripts/records.py check` enforces `status` ↔ `## Triage` consistency while
   printing a non-blocking reminder whenever `open` reviews exist.
