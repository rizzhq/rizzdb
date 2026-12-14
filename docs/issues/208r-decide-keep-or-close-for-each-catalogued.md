---
id: ISS-208r
title: "Decide keep or close for each catalogued PostgreSQL difference and pin it with a test"
status: planned
priority: P2
milestone: MS-0034
depends: [ISS-mqxj]
created: 2026-12-14
---

# ISS-208r — Decide keep or close for each catalogued PostgreSQL difference and pin it with a test

## Goal

For each entry of the difference catalogue (ISS-mqxj), decide `keep` (with the reason it is a
good choice for RizzDB; an ADR when architectural) or `close` (an issue), and pin the
documented behaviour with a test so a change in either direction is noticed (MS-0034 criteria
2–4).

Done when no catalogue entry lacks a decision and a test.
