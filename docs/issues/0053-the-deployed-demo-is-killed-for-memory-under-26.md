---
id: ISS-0053
title: "The deployed demo is killed for memory under 26 concurrent heavy queries"
status: in-progress
priority: P1
milestone: MS-0006
depends: []
split-from: ISS-0052
created: 2026-12-03
---

# ISS-0053 — The deployed demo is killed for memory under 26 concurrent heavy queries

## Goal

MS-0006's E5 (26 concurrent heavy queries on the deployed instance, 1 vCPU / 512 MiB: every
query answers or fails with the query-memory 503, no restart) failed on its baseline run
(`iss52-deployed-1`, 2026-12-03, revision `rizzdb-demo-shop-00106-7lc`): in the fourth burst
Cloud Run logged "Out-of-memory event detected in container" and "Container terminated on
signal 9"; 12 requests got Cloud Run's own 503 (connection to the instance lost) after
3.4–7.9 s, and the measurement saw a new instance afterwards. The same protocol on the bench VM
under a cgroup of 512 MiB and 1 CPU (`iss52-local-1`) peaked at 427.6 MiB RSS and kept its
process, so what Cloud Run counts against the limit beyond the process's RSS (page cache of the
database files on gen2, written files, its own overhead), or an RSS above the VM's, is not
known.

When it closes, the cause is known and fixed in the engine or in the demo's configuration
(not a larger instance), and E5 is met on the deployed service by the protocol.
