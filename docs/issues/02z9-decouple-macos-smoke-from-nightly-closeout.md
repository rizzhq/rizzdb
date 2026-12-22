---
id: ISS-02z9
title: "Decouple macos-smoke from nightly closeout failures during GitHub macOS runner shortages"
status: planned
priority: P2
depends: []
created: 2026-12-22
---

# ISS-02z9 — Decouple macos-smoke from nightly closeout failures during GitHub macOS runner shortages

## Goal

In `.github/workflows/nightly.yml`, when `macos-smoke` fails to acquire a GitHub-hosted macOS
arm64 runner within 15 minutes (`status=completed/cancelled`), `macos-smoke-retry` is still
skipped despite `if: ${{ always() && needs.macos-smoke.result == 'cancelled' }}`, marking the
entire `nightly.yml` workflow failed even when all 16/16 Linux jobs succeed.

When this closes:
1. Cross-OS Darwin/BSD socket/TLS/VFS verification (`macos-smoke`) either runs in a dedicated
   scheduled/dispatch workflow or retries reliably on runner-acquisition cancellation without
   falsely failing the Linux `nightly.yml` closeout gate during GitHub macOS runner shortages.
2. `docs/testing.md` and `scripts/watch-ci.py` reflect the updated macOS smoke workflow behavior.
