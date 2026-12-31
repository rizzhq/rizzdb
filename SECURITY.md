# Security Policy

## Reporting a Vulnerability

Please report security vulnerabilities privately through
[GitHub Private Vulnerability Reporting](https://github.com/rizzhq/rizzdb/security/advisories/new).

Do **not** open a public GitHub issue for security bugs — including authentication bypasses,
memory-safety or denial-of-service vulnerabilities in the PostgreSQL wire listener, SQL parser
crashes, or unauthorized filesystem access.

### What to Include

- A concise description of the vulnerability and its impact.
- Steps to reproduce or a minimal proof-of-concept (SQL, wire-protocol bytes, or server flags).
- Affected commit SHA or release version.

We aim to acknowledge reports within 48 hours and coordinate a fix before public disclosure.

## Supported Versions

RizzDB is currently **pre-1.0 Alpha**. Security fixes are applied to the `main` branch and
included in the next pre-release once versioned releases begin.
