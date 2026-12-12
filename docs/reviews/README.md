# Independent reviews

Independent project reviews by a fresh agent live here as `YYYY-MM-DD-<reviewer>.md` (with
optional reproduction scripts or data in `YYYY-MM-DD-<reviewer>/`). Reviews before 2026-12-03 are
in [archive/reviews/](../archive/reviews/).

## Process (lean)

1. **Independence:** Do not read existing reviews (`docs/reviews/` or `docs/archive/reviews/`) when
   writing a new one unless explicitly asked.
2. **When:** Run on demand after major milestones or before a pilot/release. Per-issue code reviews
   for concurrency, durability, or recovery stay internal ([process](../development-process.md#work))
   and are not filed here.
3. **What the reviewer produces:**
   - The report (`YYYY-MM-DD-<reviewer>.md`) with a short summary table of findings (one row per
     finding) so triage takes minutes.
   - A `P0` issue (`scripts/records.py issue new ... --priority P0`) for every confirmed
     data-safety, isolation, or liveness defect.
   - Any process or tooling friction in [docs/suggestions.md](../suggestions.md)
     (`scripts/records.py suggest`).
4. **One-shot triage:** A review without a `## Triage` section is considered **untriaged**. Triage
   it in a single commit by appending `## Triage` at the bottom mapping every finding to its
   disposition (`ISS-XXXX`, `MS-NNNN`, `accepted risk` with reason, or `dropped` with reason).
   `scripts/records.py review list` shows triage status, and `scripts/records.py check` prints a
   non-blocking reminder whenever untriaged reviews exist.
