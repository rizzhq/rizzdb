---
id: ISS-609p
title: "Inventory and reduce the transaction layer's state machines"
status: planned
priority: P2
milestone: MS-0039
depends: []
created: 2026-12-15
---

# ISS-609p — Inventory and reduce the transaction layer's state machines

## Goal

The transaction layer combines at least eight state machines and gates (engine close, bulk gate, commit fence, sidecar phase, index lifecycle, index build state and others). Inventory them with their transitions and interactions, and merge what can be merged toward one engine lifecycle and one schema-change lock per table.
