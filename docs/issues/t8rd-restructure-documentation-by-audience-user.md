---
id: ISS-t8rd
title: "Restructure documentation by audience (user, internals, project) for clarity and current-state focus"
status: planned
priority: P2
depends: []
created: 2026-12-24
---

# ISS-t8rd — Restructure documentation by audience (user, internals, project) for clarity and current-state focus

## Goal

Today the documentation mixes audiences, duplicates topics, leaks decision history into living docs,
and overloads readers with implementation detail from the very first screen:

- `README.md` (159 lines) exposes internal details (`PinPolicy::read_write_limit`, `Vfs`/`Clock`/
  `Executor` seams, `.run`/`.seg`/`.blb`, `--scrub-interval-secs`, 16 crate names, 15 doc links) to
  first-time visitors.
- `docs/` is flat and mixes user guides, engine internals, project governance (`readiness-rubric.md`,
  `development-process.md`), and historical records (`target-architecture.md`, 35-row `## Done`
  changelog in `roadmap.md`).
- User-facing guides overlap (`docs/user-guide.md` and `docs/server.md` both cover quickstart, auth,
  TLS, backup, and `verify`) and leak internal IDs (`ADR-NNNN`, `MS-NNNN`, `ISS-XXXX`,
  `PhysicalType::I128`, `Tree::Keys`). `docs/postgresql-compatibility.md` (44 KB) packs multi-sentence
  implementation notes into table cells, making it hard to scan.
- `docs/architecture.md` (497 lines) contains ~60 inline `ADR-NNNN` references and reads as an
  accumulated history rather than a concise mental model of the current engine.

When this issue closes, RizzDB will have concise, current-state-only documentation cleanly separated
by audience, with a thin `README.md` landing page and zero broken doc-parity checks or tooling links.

## Reference Inspiration

Studied in `refs/`:

- **TigerBeetle** (`refs/tigerbeetle/README.md`, `refs/tigerbeetle/docs/README.md`,
  `refs/tigerbeetle/docs/internals/docs.md`): 73-line `README.md`, hard separation between user docs
  and engine internals, progressive disclosure (*Quickstart* → *Concepts* → *Guides* → *Reference*),
  and the writing rule *"every line of documentation is a line spent — value is in concepts covered,
  word count is the cost."*
- **Apache DataFusion** (`refs/datafusion/docs/source/index.rst`): separates SQL/server users,
  embedded Rust library users, and engine contributors.
- **DuckDB & redb** (`refs/duckdb/README.md`, `refs/redb/README.md`): 60–110 line `README.md`
  focused purely on value proposition, one short runnable snippet, and pointers to docs.

## Target Structure

Keep historical/project record directories (`docs/adr/`, `docs/issues/`, `docs/milestones/`,
`docs/reviews/`, `docs/experiments/`, `docs/archive/`) in place so links inside closed records stay
intact, and organize living docs cleanly into three subdirectories under `docs/`:

```text
README.md                           # ~60–80 lines: pitch, brief alpha status, 3 bullets Why,
                                    # minimal Quick Start, two-path router (Use vs. Contribute)

docs/
  README.md                         # Short directory router (15–25 lines)

  user/                             # Audience 1: Application developers, evaluators, operators
    README.md                       # User docs index (Quickstart / Concepts / Guides / Reference)
    quickstart.md                   # Run rizzdb-server + first SQL/search/facets in 5 minutes
    concepts.md                     # Mental model (row vs. column, MVCC/SI, zero CDC), concise
                                    # positioning/alternatives + 1 short link to docs/experiments/
    guides/
      postgresql-clients.md         # Connecting psql/Python/SQLAlchemy/Drizzle/sqlx + key PG diffs
      search-and-facets.md          # Ordered, bitmap/facets, BM25 full-text, JSON
      operating.md                  # Single SSOT for server ops: auth/TLS, Docker/K8s probes,
                                    # SIGTERM drain, online backup/restore, verify/scrub
      embedded-rust.md              # In-process `rizzdb` crate usage
      demo-shop.md                  # Deploying the demo e-shop (replaces docs/deploy-demo-shop.md)
    reference/
      sql-and-pg-compat.md          # Scannable lookup table of supported SQL, PG differences,
                                    # unsupported syntax, and SQLSTATEs (replaces 44 KB wall)
      server-cli.md                 # Complete CLI flags, env vars, HTTP probes, and metrics

  internals/                        # Audience 2: Database engineers & contributors
    README.md                       # Redirects users to docs/user/; maps contributor docs
    architecture.md                 # Single concise overview (~150–200 lines) while one doc suffices:
                                    # crate layering, invariants, MVCC/commit, storage/indexes, query
    testing.md                      # Streamlined verification layers, SimVfs/oracles, commands
    contributing.md                 # Build/test workflow, references (`docs/project/references.md`),
                                    # benchmarks, and link to project process/records

  project/                          # Audience 3: Maintainers & coding agents (governance/process)
    roadmap.md                      # Current direction only (Now / Next / Later; link to milestones/)
    development-process.md          # Process SSOT
    readiness-rubric.md             # Subsystem readiness rubric & live scorecard
    references.md                   # Local `refs/` study map
    bench-gcp.md                    # Dedicated GCE benchmark host guide
    suggestions.md                  # Friction / suggestion box

  # Historical & raw records (kept in place)
  adr/  issues/  milestones/  reviews/  experiments/  archive/
```

## Editorial & Current-State Rules

1. **Current state only:** Describe how RizzDB works today. Never narrate history, migrations, or
   "previously X, now Y". History lives in git, `docs/adr/`, `docs/issues/`, and `docs/milestones/`.
2. **Zero internal leakage in `README.md` and `docs/user/`:** No `ADR-NNNN`, `MS-NNNN`, `ISS-XXXX`,
   `Phase N`, crate names (except `rizzdb` / `rizzdb-server` binaries/packages), or internal Rust
   type/file names (`PhysicalType`, `Tree::Keys`, `PinPolicy`, `.run`/`.seg`/`.blb`).
3. **Minimal ADR citations in `docs/internals/`:** Write prose for comprehension first; put optional
   `ADR-NNNN` references in a short "Design rationale" footnote per section rather than inline in
   every sentence.
4. **Digestible sizing (progressive disclosure):**
   - `README.md`: ~60–80 lines.
   - Guides: ~80–150 lines each, single topic, no duplicated CLI flag dumps (link to `reference/`).
   - `docs/internals/architecture.md`: ~150–200 lines (kept as one document until subsystem growth
     warrants splitting).
   - `docs/project/roadmap.md`: drop the 35-row `## Done` changelog table in favor of a pointer to
     `docs/milestones/` and `scripts/records.py milestone list --all`.
   - Move `docs/target-architecture.md` to `docs/archive/` (or leave a 3-line pointer only if needed
     for external/ADR links).
5. **Preserve existing automated doc contracts:** Update every script, test, workflow, and `AGENTS.md`
   reference that reads or mentions moved doc paths:
   - `crates/rizzdb-server/tests/suite/sqlstate_doc_parity.rs` (`include_str!` path to SQL/PG compat
     reference)
   - `crates/rizzdb-server/tests/suite/pg_compat_diffs.rs` (doc comments)
   - `scripts/records.py` and `scripts/tests/records_test.py` (`docs/project/{suggestions,roadmap,readiness-rubric,development-process}.md`
     and `docs/user/reference/sql-and-pg-compat.md` reminders)
   - `scripts/verify-pg-compat.py` and `.github/workflows/ci.yml` (path filters and comments)
   - `AGENTS.md` (updated links + rule against internal IDs in `docs/user/` and `README.md`)

## Acceptance Criteria

- [ ] `README.md` is ≤ 85 lines, free of engine-internal jargon/IDs, and routes clearly to
      `docs/user/` and `docs/internals/`.
- [ ] `docs/user/` covers Quickstart, Concepts (including concise positioning and benchmark pointer),
      Guides (PG clients, search/facets, operating, embedded Rust, demo-shop), and Reference (SQL/PG
      compat, server CLI) with zero `ADR-`/`MS-`/`ISS-` references and no duplicate guides.
- [ ] `docs/internals/` contains `README.md`, a concise single-file `architecture.md` (~150–200 lines),
      streamlined `testing.md`, and `contributing.md`.
- [ ] `docs/project/` holds live governance/process/roadmap docs (with `roadmap.md` trimmed of the
      historical `## Done` table), and `target-architecture.md` is archived.
- [ ] All automated checks pass: `scripts/records.py check`, `scripts/check-scripts.py`,
      `sqlstate_doc_parity`, `pg_compat_diffs`, and `scripts/check-closeout.py --pre-push`.

