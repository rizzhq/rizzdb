---
id: ISS-cc21
title: "Resource-exhaustion and hostile-environment faults: allocation failure, fd limits, slow disk, clock jumps"
status: planned
priority: P2
milestone: MS-0033
depends: []
created: 2026-12-14
---

# ISS-cc21 — Resource-exhaustion and hostile-environment faults: allocation failure, fd limits, slow disk, clock jumps

## Goal

`SimVfs` injects `write`/`fsync` errors, `ENOSPC`, torn writes, and bit-rot, but not allocation
failure (SQLite tests OOM at every allocation), file-descriptor exhaustion, slow or stalled I/O
(latency, not errors), or wall-clock jumps backwards/forwards.

When this closes: tests (simulated where possible) cover allocation failure on bounded paths
(the engine returns an error and stays consistent rather than aborting mid-commit), `EMFILE`
during open/compaction/backup, injected I/O latency and stalls (timeouts, write stalls, and
health probes behave as specified), and `SimClock` jumps (no lost commits, no stuck GC or
timers); each fault class runs in the `ISS-5twg` simulator mix once it exists.
