---
id: ISS-6xm1
title: "Fix workflow_run SHA matching and multi-job failed log fetching in watch-ci.py"
status: done
priority: P2
depends: []
created: 2026-12-09
closed: 2026-12-09
---

# ISS-6xm1 — Fix workflow_run SHA matching and multi-job failed log fetching in watch-ci.py

## Goal

Live verification of `scripts/watch-ci.py` (`ISS-j5ty`) against real commits `7ce80fe` and
`acf1e55` surfaced three concrete gaps:

1. **Drifted `headSha` on `workflow_run` (`Deploy demo`):** GitHub sets `headSha` on a
   `workflow_run` run to the current tip of `main` when the upstream `CI` run finishes, not the
   upstream commit (`7ce80fe`'s `CI` triggered `Deploy demo` `48302278566` with `headSha =
   acf1e55`). Querying only `gh run list --commit <sha>` caused both a false negative on `7ce80fe`
   (missing its `Deploy demo` and exiting `0` after `follow_up_grace`) and a false positive on
   `acf1e55` (attaching a foreign `Deploy demo` to a commit that never ran `CI`).
2. **Empty logs on multi-job fail-fast:** `gh run view <id> --log-failed` errors while sibling
   jobs in a multi-job workflow are still running, causing `failed_log_tail()` to return `[]`.
3. **Multi-push guidance & timeout alignment:** `Deploy demo` uses `cancel-in-progress: false`,
   so an older watcher can exit `1` after a follow-up push already fixed it, and `watch-ci.py`'s
   default `--timeout` (`2700 s`) exceeded `AGENTS.md`'s `NotificationTimeoutSeconds: 1800`.

## Outcome

- **`.github/workflows/deploy-demo.yml`:** Added
  `run-name: "Deploy demo (${{ github.event.workflow_run.head_sha || github.sha }})"` so every
  `Deploy demo` run embeds its exact upstream SHA in `displayTitle`.
- **`scripts/watch-ci.py`:**
  - `select_push_runs()` ignores known downstream `workflow_run` runs when the watched commit has
    no matching upstream `push` run or when `displayTitle` embeds a different 40-char SHA.
  - Added `GhCli.list_follow_up_runs()` + `match_follow_up_run()` (exact `displayTitle` SHA match
    first, falling back to `head_sha` or `[-5 s, grace]` around `upstream.updated_at` for legacy
    untagged runs) and tracked matched follow-up run IDs across polls in `watch()`.
  - Upgraded `GhCli.failed_log_tail()` to fall back to per-job REST logs
    (`gh api --allow-escape-sequences repos/.../actions/jobs/<id>/logs`) for completed failed jobs
    when `--log-failed` is unavailable mid-run, with ANSI stripping and 1 short retry.
  - Aligned default `--timeout` to `1800 s`.
- **`AGENTS.md`:** Added guidance to cancel an older `watch-ci.py` before pushing a follow-up
  commit from the same session and to check whether `origin/main` already advanced on exit `1`.
- **`scripts/tests/watch_ci_test.py`:** Added 4 new regression tests (15 total) covering foreign
  `workflow_run` filtering, embedded-SHA & timestamp fallback matching, drifted-`headSha`
  multi-poll tracking, per-job API log fallback + ANSI stripping, and `deploy-demo.yml` `run-name`
  + `1800 s` default timeout alignment.

### Verification
- Live `--once` checks on real commits: `7ce80fe` finds drifted `Deploy demo` `48302278566`
  (4/4 passed), `acf1e55` ignores foreign `Deploy demo` (2/2 passed), `aabd63c` exits `1` with
  `Build the image` failure tail.
- `scripts/check-scripts.py` (41 Python files, 16 test suites incl. 15/15 `watch_ci_test.py`,
  `shellcheck`), `scripts/records.py check`, and `cargo xtask check-disallowed` all pass locally.

