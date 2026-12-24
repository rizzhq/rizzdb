---
id: IS-t8rd
title: "Restructure documentation by audience (user, internals, project) for clarity and current-state focus"
status: done
priority: P2
depends: []
created: 2026-12-24
closed: 2026-12-24
---

# IS-t8rd — Restructure documentation by audience (user, internals, project) for clarity and current-state focus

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

Organize `docs/` into four clean top-level directories so every reader and tool knows immediately
where to look:

```text
README.md                           # ~60–80 lines: pitch, brief alpha status, 3 bullets Why,
                                    # minimal Quick Start, two-path router (Use vs. Contribute)

docs/
  README.md                         # Short directory router (15–25 lines)

  user/                             # Audience 1: Application developers, evaluators, operators
    README.md                       # User docs index (Quickstart / Concepts / Guides / Reference)
    quickstart.md                   # Run rizzdb-server + first SQL/search/facets in 5 minutes
    concepts.md                     # Mental model (row vs. column, MVCC/SI, zero CDC), concise
                                    # positioning/alternatives + 1 short link to benchmarks
    guides/
      postgresql-clients.md         # Connecting psql/Python/SQLAlchemy/Drizzle/sqlx + key PG diffs
      search-and-facets.md          # Ordered, bitmap/facets, BM25 full-text, JSON
      operating.md                  # Single SSOT for server ops: auth/TLS, Docker/K8s probes,
                                    # SIGTERM drain, online backup/restore, verify/scrub
      embedded-rust.md              # In-process `rizzdb` crate usage
      demo-shop.md                  # Deploying the demo e-shop (replaces docs/deploy-demo-shop.md)
    reference/
      sql.md                        # RizzDB SQL reference: types, DDL, queries, DML, COPY,
                                    # storage options, indexes, FTS/BM25, JSON, maintenance
      postgresql-compatibility.md   # Wire protocol, ORM/driver matrix, intentional differences vs.
                                    # PostgreSQL, unsupported syntax, and SQLSTATE table
      server-cli.md                 # Complete CLI flags, env vars, HTTP probes, and metrics

  internals/                        # Audience 2: Database engineers & contributors
    README.md                       # Redirects users to docs/user/; maps contributor docs
    architecture.md                 # Single concise overview (~150–200 lines) while one doc suffices:
                                    # crate layering, invariants, MVCC/commit, storage/indexes, query
    testing.md                      # Streamlined verification layers, SimVfs/oracles, commands
    contributing.md                 # Transparent AI-driven dev workflow + how humans contribute
                                    # (design feedback, bug reports, benchmarks, edge cases, PRs)

  project/                          # Audience 3: Maintainers & coding agents (active governance)
    roadmap.md                      # Current direction only (Now / Next / Later; link to milestones)
    development-process.md          # Process SSOT
    readiness-rubric.md             # Subsystem readiness rubric & live scorecard
    references.md                   # Local `refs/` study map
    bench-gcp.md                    # Dedicated GCE benchmark host guide
    suggestions.md                  # Friction / suggestion box

  records/                          # Historical & structured project records (tidied into one home)
    README.md                       # Short index of record types and retention rules
    adr/                            # ADR-NNNN lasting design decisions
    issues/                         # IS-XXXX issue records (renamed from ISS-XXXX)
    milestones/                     # MS-NNNN milestone records
    reviews/                        # Independent reviews & reproducers
    experiments/                    # Benchmark reports & runs.tsv (standing vs. per-issue results)
    archive/                        # Pre-records P0–P4 history + archived target-architecture.md
```

## Editorial, History & Prefix Rules

1. **Current state only:** Describe how RizzDB works today. Never narrate history, migrations, or
   "previously X, now Y". History lives in git and `docs/records/`.
2. **Zero internal leakage in `README.md` and `docs/user/` (enforced by tooling):** No `ADR-NNNN`,
   `MS-NNNN`, `IS-XXXX` / `ISS-XXXX`, `Phase N`, internal crate names (anything beyond public
   `rizzdb` / `rizzdb-server`, plus `rizzdb-demo-shop` in `demo-shop.md`), or internal Rust/on-disk
   identifiers (`PhysicalType`, `Tree::Keys`, `PinPolicy`, `SimVfs`, `SimClock`, `QueryMemoryPool`,
   `JsonShredded`, `.run`/`.seg`/`.blb`, `xtask`, `nextest`).
3. **Tooling enforcement (`cargo xtask check-disallowed`):**
   - Add a user-docs hygiene check (with positive/negative fixtures, matching existing `xtask` lints)
     over `README.md` and `docs/user/**/*.md` that fails CI (`records.yml` and `ci.yml`) on any
     forbidden internal ID, internal crate name, or internal identifier above.
   - Check local relative markdown links across `README.md` and `docs/{user,internals,project}/` so
     broken links are caught automatically.
4. **AI-first `docs/internals/contributing.md`:** State clearly that day-to-day implementation is
   AI-driven under human direction (`AGENTS.md`, `docs/project/development-process.md`), while human
   engineers and users can meaningfully contribute via architectural/design feedback, bug reports,
   SQL/PG edge cases, benchmarks, and PRs.
5. **Minimal ADR citations in `docs/internals/`:** Write prose for comprehension first; put optional
   `ADR-NNNN` references in a short "Design rationale" footnote per section rather than inline in
   every sentence.
6. **Historical records cleanup & `ISS-XXXX` → `IS-XXXX` prefix rename:**
   - Consolidate `adr/`, `issues/`, `milestones/`, `reviews/`, `experiments/`, and `archive/` under
     `docs/records/` with a clean `docs/records/README.md`, move `docs/target-architecture.md` into
     `docs/records/archive/`, and cleanly distinguish standing benchmarks from per-issue snapshots in
     `docs/records/experiments/README.md` (renaming `iss-*-results.md` → `is-*-results.md`).
   - Rename the issue prefix from `ISS-XXXX` to `IS-XXXX` across `scripts/records.py`,
     `scripts/tests/records_test.py`, `tools/xtask/src/refs.rs` (refusing legacy `ISS-XXXX` as
     `OldIssue`, matching existing legacy-form rejections), `tools/xtask/src/lint/runner.rs`, all
     non-archive records under `docs/records/`, `docs/project/`, `AGENTS.md`, and helper scripts.
     Leave frozen `docs/records/archive/` untouched (already excluded from `xtask` ref checks).
7. **Digestible sizing (progressive disclosure):**
   - `README.md`: ~60–80 lines.
   - Guides: ~80–150 lines each, single topic, no duplicated CLI flag dumps (link to `reference/`).
   - `docs/internals/architecture.md`: ~150–200 lines (kept as one document until subsystem growth
     warrants splitting).
   - `docs/project/roadmap.md`: drop the 35-row `## Done` changelog table in favor of a pointer to
     `docs/records/milestones/` and `scripts/records.py milestone list --all`.
8. **Preserve existing automated doc contracts:** Update every script, test, workflow, and `AGENTS.md`
   reference that reads or mentions moved doc paths:
   - `crates/rizzdb-server/tests/suite/sqlstate_doc_parity.rs` (`include_str!` path to
     `docs/user/reference/postgresql-compatibility.md`)
   - `crates/rizzdb-server/tests/suite/pg_compat_diffs.rs` (doc comments)
   - `scripts/records.py` and `scripts/tests/records_test.py` (`docs/records/{issues,adr,milestones,reviews}`,
     `docs/project/{suggestions,roadmap,readiness-rubric,development-process}.md`, and
     `docs/user/reference/postgresql-compatibility.md` reminders)
   - `scripts/verify-pg-compat.py`, `.github/workflows/ci.yml`, and `.github/workflows/records.yml`
   - `AGENTS.md` (updated paths, `IS-XXXX` prefix, and user-doc hygiene rules)

## Acceptance Criteria

- [x] `README.md` is ≤ 85 lines, free of engine-internal jargon/IDs, and routes clearly to
      `docs/user/` and `docs/internals/`.
- [x] `docs/user/` covers Quickstart, Concepts (including concise positioning and benchmark pointer),
      Guides (PG clients, search/facets, operating, embedded Rust, demo-shop), and Reference (`sql.md`,
      `postgresql-compatibility.md`, `server-cli.md`) with zero internal leakage and no duplicate guides.
- [x] `docs/internals/` contains `README.md`, a concise single-file `architecture.md` (~150–200 lines),
      streamlined `testing.md`, and AI-first `contributing.md`.
- [x] `docs/project/` holds live governance/process/roadmap docs (with `roadmap.md` trimmed of the
      historical `## Done` table).
- [x] `docs/records/` consolidates `adr/`, `issues/`, `milestones/`, `reviews/`, `experiments/`, and
      `archive/` (including archived `target-architecture.md`) with a clean `docs/records/README.md`.
- [x] Issue prefix is migrated from `ISS-XXXX` to `IS-XXXX` across tooling (`scripts/records.py`,
      `tools/xtask`), active/non-archive records, scripts, and `AGENTS.md`, with legacy `ISS-XXXX`
      rejected by `xtask`.
- [x] `cargo xtask check-disallowed` enforces zero internal leakage in `README.md` and `docs/user/`
      plus local markdown link validity (with unit/fixture tests).
- [x] All automated checks pass: `scripts/records.py check`, `scripts/check-scripts.py`,
      `cargo xtask check-disallowed`, `sqlstate_doc_parity`, `pg_compat_diffs`, and
      `scripts/check-closeout.py --pre-push`.

## Outcome

- Restructured all documentation into four clear top-level directories under `docs/` (`user/`,
  `internals/`, `project/`, `records/`) with a thin 78-line `README.md` landing page and 12-line
  `docs/README.md` router.
- Built audience-separated user docs (`docs/user/{quickstart,concepts}.md`, five focused guides in
  `docs/user/guides/`, and three scannable references in `docs/user/reference/{sql,postgresql-compatibility,server-cli}.md`)
  and removed the 7 overlapping/dense flat docs from `docs/`.
- Distilled engine contributor docs in `docs/internals/` (`README.md`, 146-line single-file
  `architecture.md`, 91-line `testing.md`, and AI-first `contributing.md`), trimmed the historical
  `## Done` table from `docs/project/roadmap.md`, and archived `target-architecture.md` under
  `docs/records/archive/`.
- Migrated issue identifiers from `ISS-XXXX` to `IS-XXXX` across `scripts/records.py`,
  `tools/xtask/src/refs.rs` (rejecting legacy `ISS-XXXX` as `OldIssue`), non-archive records, SQL
  skip tags, helper scripts, and `AGENTS.md`.
- Added `tools/xtask/src/lint/doc_rules.rs` (+ fixture `tests/fixtures/docs/user_docs.md`) to enforce
  zero internal leakage in `README.md` and `docs/user/**` and verify all relative markdown links in
  living docs; upgraded `crates/rizzdb-server/tests/suite/sqlstate_doc_parity.rs` to live-verify all
  31 documented `SQLSTATE` codes directly.
- Also aligned `CI_NEXTEST_TARGETS` in `scripts/check-closeout.py` and `.github/workflows/ci.yml`
  with the existing `pgwire_decoupled` test target so `scripts/check-scripts.py` passes cleanly.

