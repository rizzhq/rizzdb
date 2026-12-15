---
id: ISS-11ja
title: "Index-versus-scan oracle after crash and recovery"
status: planned
priority: P1
milestone: MS-0040
depends: []
created: 2026-12-15
---

# ISS-11ja — Index-versus-scan oracle after crash and recovery

## Goal

Extend the crash simulation so that after every simulated crash and recovery each bitmap, JSON path, full-text and ordered index returns exactly what a full table scan returns at the same snapshot.
