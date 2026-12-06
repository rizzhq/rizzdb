---
id: ISS-0011
title: "pgwire Extended Query Protocol, auth/TLS & timeouts"
status: in-progress
priority: P1
milestone: MS-0007
depends: [ISS-0009]
---

# ISS-0011 — pgwire Extended Query Protocol, auth/TLS & timeouts

## Goal

- Extended Query Protocol (`Parse`/`Bind`/`Execute`/`Describe`) and server-side prepared
  statements for `psycopg`/`sqlx`/`tokio-postgres`; authentication & TLS; online backup command
  over the server; connection and idle-transaction timeouts; metrics endpoint.
