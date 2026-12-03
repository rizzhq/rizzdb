---
id: ISS-0053
title: "The deployed demo is killed for memory under 26 concurrent heavy queries"
status: done
closed: 2026-12-03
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

## Behavior

- **Diagnosis** (`measure` run 47219026566, 2026-12-03, revision of `a8e1743`; `/api/memory`
  sampled every 250 ms during E5): Cloud Run counts the container's cgroup (v1, limit 512 MiB),
  which held, right after the start, 61 MiB of `shmem` beside the process (RSS 142 MiB) and the
  page cache (172 MiB). Under the bursts RSS reached 332 MiB, and the cgroup 512 MiB at the
  sampled peak (the cache was reclaimed; that run was not killed). The 61 MiB are the
  database's index files (19 MB), its full-text file (42 MB) and its manifest: files of the
  image that the engine opened for writing (`Vfs::open`, read and append) only to read them,
  so the overlay filesystem copied each whole into its memory-backed upper layer.
- **The engine reads the files a manifest references read-only:** `open_small_file` (index,
  table and system files), the full-text index's load and the manifest's read use
  `Vfs::open_read`; `VfsReadFile::read_all` reads a whole file. Only the WAL (and files
  being written) is opened for writing.

## Tests

- `persisted_recovery::an_open_writes_no_referenced_file` (both row storages): after a
  checkpoint with persisted indexes, an open and the attaches open nothing but WAL segments
  for writing (a recording `Vfs`). Mutation-checked: an extra `Vfs::open` in
  `open_small_file` fails it.


## Outcome

Delivered as specified. On the deployed service (`measure` run 47222197712, revision of
`c61feb4`, E3–E5 by MS-0006's protocol; the report's label names the dispatching commit
`a849d38`, whose deploy waited behind the run): `shmem` right after the start 61 → 2 MiB,
and so through the whole E5 burst; E5 **met**: 104 requests, 56 answered, 48 refused with the
query-memory 503, no other failure, no restart, peak RSS 429 MiB (limit 480). The cgroup still
reaches its 512 MiB limit at the sampled peak (511.7 MiB), all of it page cache beyond the
RSS, which the kernel reclaims (it fell from 166 to 94 MiB during the burst) rather than kill
the process. The gate: E5 on the deployed demo and
`persisted_recovery::an_open_writes_no_referenced_file`.
