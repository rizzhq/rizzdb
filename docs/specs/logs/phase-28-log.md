# Phase 28 log

Spec: [phase-28-process-and-tooling.md](../phase-28-process-and-tooling.md). Every claim here
rests on **local checks only** until GitHub Actions starts jobs again (item 7).

## Implementation notes

- **2026-11-26, environment.** `cargo-nextest 0.9.152` and the 16 repositories of `refs/` were
  present at session start (the setup script of row 68 works). Actions refused run
  `45814372360` for billing. Baseline on `9b9f1c0`: clippy clean, `ci` profile 1 274 passed,
  57 skipped, 138 s on the 4-vCPU session host.
- **2026-11-26, measured before approval.** The loom build lists 99 lib tests; the filter
  `loom` selects 49 (43 loom, 6 `bloom::tests::*`). The loom build has 16 warnings (14 in
  `nexdb-txn`, 2 in `nexdb-lsm`). `cargo clippy --release -D warnings` fails in `nexdb-lsm`
  (variant `Unaccounted` never constructed); later crates not reached.
- **2026-11-26, shellcheck.** Not installed; installing it (`pip install shellcheck-py`) was
  refused by the session's permission classifier, for the reviewer and for the coordinator.
  Not worked around: the script lint runs without it locally and says so (spec, Lints).

## Review log

Spec review, round 1 (fresh agent, 2026-11-26): no blocking finding, 8 major, 14 minor.

| Item | Source | Finding (symbol or file) | Resolution |
| --- | --- | --- | --- |
| spec | round 1, 1 (major) | Crash campaign: no rule for a failing run while engine changes are out of scope | Fixed: the criterion is "one full run, summary in the log"; a failure is placed in Phase 30a by a decision-log row and blocks the close while unplaced |
| spec | round 1, 2 (major) | The CI parts of criteria 2, 3 and the edited `ci.yml` cannot be verified without Actions | Fixed: criteria say "committed"; item 7 covers the first hosted run of every workflow |
| spec | round 1, 3 (major) | A `scripts` job inside `ci.yml` cannot have its own path filter | Fixed: a separate `scripts.yml` |
| spec | round 1, 4 (major) | `check-scripts.sh` per push contradicts "CI runs the same" | Fixed: not per push; runs when `scripts/` changes, locally and in `scripts.yml` |
| spec | round 1, 5 (major) | `development-process.md` not updated for the new full-tier command; tools missing from the environment | Fixed: the process document changes with item 1 (row 79); `AGENTS.md` setup line; suggestion-box line for the environment |
| spec | round 1, 6 (major) | Half of the README's headings had no verdict | Fixed: a verdict per heading |
| spec | round 1, 7 (major) | Comparison table too open for a protocol frozen once data exists | Fixed: the spec lists the parameters the document must fix; the check is "no open parameter" |
| spec | round 1, 8 (major) | Style fixes in `gce-startup.sh` are untestable | Fixed: no behavioural edit in that file in this phase |
| spec | round 1, 9–10 (minor) | Loom command not written out; `loom_` filter fragile against future `bloom_*` names | Fixed: the command is in the spec; `publish::loom` is renamed so one filter suffices; a permanent textual rule with a fixture |
| spec | round 1, 11 (minor) | Warning counts unmeasured | Fixed: measured (notes above) and in the spec |
| spec | round 1, 12 (minor) | `release-checked` not covered by release clippy | Recorded in the spec: debug assertions are on in that profile, so debug clippy covers it |
| spec | round 1, 13 (minor) | "logged there" is not the triage rule | Fixed: a decision-log row places it |
| spec | round 1, 14 (minor) | Doctest directory handling conditional | Fixed: `SimVfs` |
| spec | round 1, 15–18 (minor) | Raw output: comparison tool unnamed, gateway 404 ambiguity, recovery path, defaults | Fixed: `verify-raw.sh`, retry-then-stop, last commit recorded in the README, defaults stated |
| spec | round 1, 19 (minor) | Criterion 4's title against the fallback | Fixed: "that the bucket holds" |
| spec | round 1, 20 (minor) | Campaign archive is ephemeral locally | Fixed: summary verbatim in this log; the triage row closes with the hosted run |
| spec | round 1, 21 (minor) | The ADR index does not map RFC sections | Fixed: the banner lists ADRs 0013–0021 with status; section claims only from ADR text |
| spec | round 1, 22 (minor) | Two hosted runs needed; status with item 7 pending | Fixed |
| spec | round 1, note | "amends ADR N" lint suggestion unaddressed | Out of scope, left for the user's triage (spec, Scope) |

No second round: no blocking finding, and every fix is a narrowing or a stated rule.
