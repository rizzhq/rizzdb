---
id: ISS-k1f1
title: "CI watching and resilience: nightly, latest code commit, runners and mirrors"
status: planned
priority: P2
depends: []
created: 2026-12-17
---

# ISS-k1f1 — CI watching and resilience: nightly, latest code commit, runners and mirrors

## Goal

CI problems that cost time or showed red for reasons outside the code:

- `nightly.yml` was red for three runs before anyone looked: `watch-ci.py` watches push
  workflows only.
- After a docs-only commit, `watch-ci.py` reports success while the parent code commit's CI is
  still running. It should follow the newest commit with code workflows.
- `macos-smoke` was cancelled twice with no steps when GitHub had no macOS runner. Retry it or
  let it soft-fail on runner-acquisition timeouts.
- compat-smoke's `apt-get update` failed on an unrelated Microsoft source list (403).
- The demo deploy failed pulling `moby/buildkit` anonymously from Docker Hub
  (`authentication required`).

When this closes, a nightly failure is reported to the session that caused it, and the three
external failures are retried or no longer reached.
