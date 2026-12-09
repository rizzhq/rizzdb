---
id: ISS-6gqb
title: "A single SQL statement aborts or pins the server: IN-subquery stack overflow, parameter-number allocation, unmetered join output, type-mismatch panics, no statement deadline"
status: planned
priority: P0
depends: []
split-from: ISS-w2e6
created: 2026-12-09
---

# ISS-6gqb — A single SQL statement aborts or pins the server: IN-subquery stack overflow, parameter-number allocation, unmetered join output, type-mismatch panics, no statement deadline

## Goal

One SQL statement from any session takes the server down or pins it ([the review](../reviews/2026-12-09-fable.md), findings C1 to C5;
all reproduced, C1, C3 and C5 on a release build).

- **C1:** `v IN (SELECT …)` with 20,000 subquery rows overflows the stack: process abort.
- **C2:** `SELECT $2000000000` allocates by parameter number: process abort.
- **C3:** a cross or non-equi join's output is built before it is charged to the memory pool:
  allocation failure, process abort.
- **C4:** `NULLIF(1, 'a')`, `CASE 1 WHEN 'a' …`, `COALESCE(int_col, 'x')` panic the connection
  thread (and, from the code, leak a connection slot).
- **C5:** no statement deadline or cancellation; `SELECT DISTINCT <expression>` is quadratic.

When this closes: no statement text or parameter can abort the process or run unbounded: type
errors are errors, expression depth and parameter numbers are bounded, every operator's
output is charged, a statement has a deadline and stops when its client is gone, and a panic
in a session is contained and counted. A SQL fuzzer asserting "never panics" runs in CI.
