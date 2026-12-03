---
id: ISS-0031
title: "LSM open-fd cap & WAL backup trim"
status: done
depends: [ISS-0012]
---

# ISS-0031 — LSM open-fd cap & WAL backup trim

## Outcome

An engine keeps at most `LsmConfig::max_open_runs` (512) run files open, least recently used
closed and reopened on a read ([ADR-0043](../adr/0043-bounded-open-run-files.md)); an online
backup exports sealed WAL segments without their preallocated zeros.

## Specs

Phases [65](../archive/phases/phase-65-open-run-files-and-wal-trim.md)
