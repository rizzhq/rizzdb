# Contributing to RizzDB

Thank you for your interest in RizzDB!

## How to Contribute

RizzDB is open-source (dual-licensed under Apache-2.0 or MIT). We welcome contributions in the form
of **bug reports, minimal reproducers, compatibility reports, and feature or design feedback** via
GitHub Issues. However, **we do not currently accept code contributions (pull requests)**.

Because RizzDB's day-to-day implementation is AI-driven under tight human architectural direction,
unsolicited pull requests will be closed without merge. The highest-leverage ways to help improve
RizzDB are:

- **Bug reports & minimal reproducers:** SQL edge cases, PostgreSQL driver or ORM
  incompatibilities, unexpected query plans, performance surprises, or crash/data-integrity bugs.
- **Feature & workload feedback:** real-world schemas, mixed OLTP + search + analytics workloads,
  and missing PostgreSQL features you need.
- **Architecture & design critiques:** feedback on our storage, transaction, indexing, query
  execution, or wire-protocol design in [Engine Internals](docs/internals/architecture.md) and
  [Architecture Decision Records](docs/adr/README.md).

## Reporting Bugs or Requesting Features

Please open an issue on [GitHub Issues](https://github.com/rizzhq/rizzdb/issues/new/choose) using
the bug report or feature request template. Including a minimal SQL reproducer and client/driver
version makes issues much faster to investigate and fix.

## Security Vulnerabilities

Please do **not** report security vulnerabilities in public GitHub issues. Use GitHub Private
Vulnerability Reporting as described in [SECURITY.md](SECURITY.md).
