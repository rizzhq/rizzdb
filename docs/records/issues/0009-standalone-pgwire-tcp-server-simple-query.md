---
id: IS-0009
title: "Standalone pgwire TCP server (Simple Query)"
status: done
depends: [IS-0005, IS-0008]
---

# IS-0009 — Standalone pgwire TCP server (Simple Query)

## Outcome

Zero-dependency PostgreSQL v3.0 TCP server (`rizzdb::server`, `rizzdb-server` CLI) with Simple
Query (`'Q'`), transactions, `SET`/`SHOW`, SQLSTATE errors, disconnect cleanup, and graceful
shutdown.

## Specs

Phases [35](../archive/phases/phase-35-facade-and-pgwire-server.md)
