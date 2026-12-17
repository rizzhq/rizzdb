---
id: ISS-k1f1
title: "CI watching and resilience: nightly, latest code commit, runners and mirrors"
status: done
priority: P2
depends: []
created: 2026-12-17
closed: 2026-12-17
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

## Outcome

- **Nightly failures reach the pushing session.** After the push workflows pass, `watch-ci.py`
  reads the jobs of the latest completed `nightly.yml` run on `main`. A failed job exits `5` with
  the job list and log tail; a job GitHub cancelled before any step ran is printed as a warning.
  `--no-nightly` turns the check off. `AGENTS.md` says exit `5` is handled like exit `1`.
- **Docs-only commits wait for their code commit.** When the watched commit ran no `CI`,
  `watch-ci.py` also watches the nearest of its 20 ancestors that did.
- **macOS runner.** `nightly.yml` runs `macos-smoke-retry` once when `macos-smoke` was cancelled
  and the workflow itself was not. The latest nightly (`cd0b8cd`) had `macos-smoke` cancelled
  again without a runner, so this was still needed.
- **apt.** Every PostgreSQL install step in `ci.yml` and `nightly.yml` removes the runner image's
  Microsoft source before `apt-get update`.
- **Docker Hub.** The demo deploy's buildx pulls BuildKit from `mirror.gcr.io` instead of Docker
  Hub.

Checks: watch-ci unit tests (17) and a live run on `d245b2b` (it followed `4eb589a` and printed
the nightly warning); `check-scripts` ok (shellcheck not run); pre-push 13/13. The workflow
changes are verified by this push's CI and demo deploy and by the next nightly.

Follow-up: the first nightly whose `macos-smoke` GitHub cancelled without a runner skipped
`macos-smoke-retry`, because a cancelled dependency makes `cancelled()` true in the dependent
job. The retry now runs on `always() && needs.macos-smoke.result == 'cancelled'`.
