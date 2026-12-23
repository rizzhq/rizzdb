---
id: ISS-567p
title: "Add deterministic ordered-index readiness guard and audit tests for missing wait_index_ready"
status: planned
priority: P2
depends: []
created: 2026-12-23
---

# ISS-567p — Add deterministic ordered-index readiness guard and audit tests for missing wait_index_ready

## Goal

Audit tests across the workspace that call `create_ordered_index*` (which builds asynchronously) and ensure every test expecting an immediately usable ordered index waits deterministically via `wait_index_ready` (or a new convenience helper such as `create_ordered_index_ready` under test helpers / `Engine`), eliminating CPU-speed-sensitive `NotCovered` flakes on slower CI runners.
