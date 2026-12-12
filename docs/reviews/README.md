# Independent reviews

Independent project reviews by a fresh agent live here as `YYYY-MM-DD-<reviewer>.md` with an
optional companion directory `YYYY-MM-DD-<reviewer>/` for reproduction scripts and evidence. Reviews
before 2026-12-03 are in [archive/reviews/](../archive/reviews/).

## Process (lean)

1. **Independence:** Do not read existing reviews (`docs/reviews/` or `docs/archive/reviews/`) when
   writing a new one unless explicitly asked.
2. **When:** Run on demand after major milestones or before a pilot/release. Per-issue code reviews
   for concurrency, durability, or recovery stay internal ([process](../development-process.md#work))
   and are not filed here.
3. **What the reviewer produces:**
   - The report (`YYYY-MM-DD-<reviewer>.md`) with a short summary table of findings (one row per
     finding) so triage takes minutes.
   - **Reproduction & artifacts (`YYYY-MM-DD-<reviewer>/`):** Put any self-contained probe or
     reproducer script (`*.py` / `*.sql` — never `*.sh`, which `scripts/check-scripts.py` rejects),
     compact JSON/text outputs, and inputs in a companion directory matching the report name (e.g.
     `docs/reviews/2026-12-12-astra/`), and include the exact run command in a `## Reproduction`
     section of the report. Keep temporary DB directories and build outputs in `/tmp` (never commit
     binaries, data dirs, or large logs) and clean up any spawned servers on exit. These artifacts
     stay as frozen point-in-time evidence; permanent regression tests belong in `crates/*/tests/`
     or `scripts/verify-pg-compat.py` once triaged.
   - A `P0` issue (`scripts/records.py issue new ... --priority P0`) for every confirmed
     data-safety, isolation, or liveness defect.
   - Any process or tooling friction in [docs/suggestions.md](../suggestions.md)
     (`scripts/records.py suggest`).
4. **One-shot triage:** A review without a `## Triage` section is considered **untriaged**. Triage
   it in a single commit by appending `## Triage` at the bottom mapping every finding to its
   disposition (`ISS-XXXX`, `MS-NNNN`, `accepted risk` with reason, or `dropped` with reason).
   `scripts/records.py review list` shows triage status, and `scripts/records.py check` prints a
   non-blocking reminder whenever untriaged reviews exist.
