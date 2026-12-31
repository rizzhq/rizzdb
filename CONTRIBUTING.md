# Contributing to RizzDB

Thank you for your interest in RizzDB!

## Open-Source, Not Open-Contribution

RizzDB is open-source (dual-licensed under Apache-2.0 or MIT), and **GitHub Issues are open and
welcome**. However, **we do not accept external pull requests** at this time.

Because RizzDB's day-to-day implementation is AI-driven under tight human architectural direction,
unsolicited pull requests will be closed without merge. If you want to help improve RizzDB, the
highest-leverage ways to contribute are:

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
