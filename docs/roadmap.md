# RizzDB Roadmap

The strategic plan: the milestone the work is on now, the next ones, and the long-term
direction. It is written by hand and changed when the user moves the focus to another
milestone. A milestone is a goal for one area, reached by issues ([docs/issues/](issues/README.md));
an issue names its milestone in its front matter (`milestone: <key>`), and the next issue is
the highest priority of the current milestone
(`scripts/records.py issue list --milestone <key>`). Issues without a milestone wait in the
backlog (`scripts/records.py issue list`).

- **Status:** Living plan (milestones since 2026-12-03; the fixed milestone plans P0–P4 before
  that are in [archive/](archive/)).
- **Milestone keys** are the backticked names below; `scripts/records.py check` refuses an issue
  whose milestone is not declared here.

## Now

### `demo` — The demo on Cloud Run is fast and robust

The deployed demo (1 vCPU / 512 MiB, scale to zero) is where RizzDB is seen: its first requests
after a start, its requests after others, and its cold start. The profile (ISS-0041) shows where
the time goes; each issue removes one cost it shows, measured on the deployed instance.

- **Done when:** the user moves the focus (a measurable target is still to be set).
- **Issues:** `scripts/records.py issue list --milestone demo`.

## Next

### `clients` — Real clients over the wire

PostgreSQL drivers (`psycopg`, `sqlx`, `tokio-postgres`) work against the server, with
authentication, TLS and timeouts; the embedding API is complete.

### `parity` — Measured against PostgreSQL, SQLite and DuckDB

The standing comparison table on the measurement host says how far RizzDB is from each, and
the largest gaps close.

## Later

- `verification` — crash loops with concurrent writers, fuzzing, more loom models, fault
  injection.
- `scaling` — multi-way joins and spilling, partitions, replication.
- `extensions` — new index families, an extension framework and serializable isolation.
