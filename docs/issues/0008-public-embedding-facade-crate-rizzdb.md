---
id: ISS-0008
title: "Public embedding facade crate (`rizzdb`)"
status: done
depends: []
---

# ISS-0008 — Public embedding facade crate (`rizzdb`)

## Outcome

Top-level `crates/rizzdb` hiding internal crates, exposing `Database`, `DatabaseConfig`
(`embedded()`), `Connection`, `PreparedStatement`, typed `RowRef` accessors (`get_bytes`),
`events` / `events_lazy`, online `backup`, `settle`, and `close`.

## Specs

Phases [35](../archive/phases/phase-35-facade-and-pgwire-server.md), [36](../archive/phases/phase-36-oltp-read-path-and-prepared-statements.md), [37](../archive/phases/phase-37-projected-pk-reads-and-embedded-wal.md)
