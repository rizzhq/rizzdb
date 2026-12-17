---
id: ISS-bxvb
title: "Move the LSM authority out of rizzdb-txn and make the reference store test-only"
status: planned
priority: P2
milestone: MS-0041
depends: [ISS-mbzj]
created: 2026-12-15
---

# ISS-bxvb — Move the LSM authority out of rizzdb-txn and make the reference store test-only

## Goal

About 10k lines of storage code live inside the transaction crate behind a 25-method reader trait, and the in-memory reference authority is still selectable in production configuration. Move the LSM authority behind a narrower storage trait in its own crate and compile the reference store only for tests.
