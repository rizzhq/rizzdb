---
id: ISS-9d61
title: "Add pgbouncer and Cockroach encoding/concurrency sparse paths to fetch-refs and codify reference-study playbook"
status: done
priority: P2
depends: []
created: 2026-12-23
closed: 2026-12-23
---

# ISS-9d61 — Add pgbouncer and Cockroach encoding/concurrency sparse paths to fetch-refs and codify reference-study playbook

## Goal

Add `pgbouncer` and the missing CockroachDB sparse paths (`pkg/sql/rowenc`, `pkg/util/encoding`, `pkg/kv/kvserver/concurrency`) to `scripts/fetch-refs.py` (with optional selective repo filtering `./scripts/fetch-refs.py [name ...]`), verify them against live clones in `refs/`, and codify the repeatable 5-step reference-project study playbook in `docs/development-process.md` and `docs/references.md`.

## Outcome

- Updated [`scripts/fetch-refs.py`](../../scripts/fetch-refs.py) to include `pgbouncer` (`github.com/pgbouncer/pgbouncer`), extend `cockroach` sparse checkout with `pkg/sql/rowenc`, `pkg/util/encoding`, and `pkg/kv/kvserver/concurrency`, and accept optional positional repo names for fast selective updates (`./scripts/fetch-refs.py cockroach pgbouncer`). Verified live sync into `refs/` and added unit test coverage in [`scripts/tests/fetch_refs_test.py`](../../scripts/tests/fetch_refs_test.py).
- Codified the 5-step reference-project study playbook (map & sync → parallel 2–4 reference study → stress-test against RizzDB invariants → `Confirmed`/`Refine`/`Rethink` verdict with verified `refs/` paths → persist refinements & topic rows) in [`docs/development-process.md`](../development-process.md) and [`docs/references.md`](../references.md), and added verified topic and repository rows for `pgbouncer` and the new CockroachDB directories.

