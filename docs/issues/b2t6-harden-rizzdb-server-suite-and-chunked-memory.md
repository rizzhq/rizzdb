---
id: ISS-b2t6
title: "Harden rizzdb-server::suite and chunked_memory_bound against profile.ci contention timeouts"
status: planned
priority: P2
depends: []
created: 2026-12-19
---

# ISS-b2t6 — Harden rizzdb-server::suite and chunked_memory_bound against profile.ci contention timeouts

## Goal

Under transient 4-vCPU contention during `scripts/check-closeout.py --pre-push`, seven
`rizzdb-server::suite` tests and `rizzdb-txn::chunked_memory_bound` hit `[profile.ci]`'s 5 s
terminate timeout (`slow-timeout = { period = "1s", terminate-after = 5 }`), then passed on retry.

Inspect `rizzdb-server::suite` and `rizzdb-txn::chunked_memory_bound` runtime under `[profile.ci]`
(including under CPU contention) and harden them — via nextest `threads-required` scheduling and/or
lighter debug fixture sizing where safe without losing coverage — so repeated `[profile.ci]` runs
complete cleanly with ample headroom under the 1 s slow warning and 5 s terminate budget.
