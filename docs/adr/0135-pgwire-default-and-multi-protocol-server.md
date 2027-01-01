# ADR-0135 — `pgwire` v3.0 default over a multi-protocol server architecture

- **Status:** accepted
- **Created:** 2026-12-11
- **Related:** [ADR-0058](0058-layered-sql-dialect-postgresql-compatibility.md), [ADR-0110](0110-event-driven-server-runtime-pre-auth.md)

## Context

`rizzdb-server` serves interactive OLTP applications, drivers, and ORMs today, while analytical
bulk transfers, search/facet queries, and future replication workloads can outgrow row-oriented
PostgreSQL wire framing. Coupling the database engine or server lifecycle directly to `pgwire`
would make adding specialized transports invasive later.

## Decision

Adopt PostgreSQL wire protocol (`pgwire`) v3.0 as the **default client protocol**, while keeping
the server architecture **multi-protocol over one protocol-agnostic `Engine`**:

- Protocol framing, session translation, and wire-level encoding live strictly in Layer 2
  (`rizzdb-server` protocol modules), decoupled from Layer 0/1 (`rizzdb-txn`, `rizzdb-exec`,
  `rizzdb-query`) per [ADR-0058](0058-layered-sql-dialect-postgresql-compatibility.md).
- Additional transports (such as binary WAL replication, Arrow Flight SQL for columnar analytics,
  or HTTP/JSON search endpoints) attach directly to the same `Engine` and `Database` facade
  alongside `pgwire` without changing core execution or storage contracts.

## Alternatives considered

- **Custom proprietary wire protocol only:** Blocks instant adoption across existing PostgreSQL
  drivers, ORMs, BI tools, and `psql`.
- **Bind the engine and query layer directly to `pgwire` types:** Simplifies initial server plumbing
  but forces every future transport (columnar streaming, replication, embedded Rust API) to route
  through row-oriented `pgwire` serialization.

## Consequences

- Mainstream PostgreSQL drivers and ORMs work out of the box on port 5432.
- The embedded Rust facade (`rizzdb`) and future columnar or replication protocols share the exact
  same query execution, cancellation, and MVCC semantics without wire-format coupling.

*Current specification:* [Server & Security](../internals/server-and-security.md).
