---
id: ISS-n68q
title: "Test the SQLSTATEs named in docs/postgresql-compatibility.md against the server"
status: planned
priority: P2
milestone: MS-0031
depends: []
created: 2026-12-15
---

# ISS-n68q — Test the SQLSTATEs named in docs/postgresql-compatibility.md against the server

## Goal

`docs/postgresql-compatibility.md` said locking reads are rejected with `0A000` while the parser
returned `42601`; nothing checks the SQLSTATEs that document names. Add a test that runs one
statement per row of the document that names a SQLSTATE and compares the server's answer, so the
document cannot drift from the engine (from the MS-0036 suggestion triage).
