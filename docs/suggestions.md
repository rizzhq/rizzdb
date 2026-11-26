# Suggestion box

Friction and improvement ideas noticed by agents while working: about the process, the tooling,
the instructions or the codebase. Append one dated line as soon as you notice something; do not
wait for a retro and do not fix it out of scope. The user triages the open entries at each phase
close ([process](development-process.md#delegation-and-the-users-checkpoints)); an entry is then
marked `accepted` (with where it went), `rejected` (with a reason) or stays `open`.

| Date | Phase | Suggestion | Status |
| --- | --- | --- | --- |
| 2026-11-26 | P3 / 28 | The Actions workflow has not run since 2026-11-14; start the full matrix by hand once the minutes return on 2026-12-01 and record the first result, including the fast job's duration on the hosted runner | open |
| 2026-11-26 | P3 / 28 | The loom command's filter `loom` also matches `bloom` tests, and the loom build is not warning-clean; give it an exact module filter and `-D warnings` | open |
| 2026-11-26 | P3 / 28 | `cargo test --doc --workspace` runs zero doctests; either add a compiling create/write/query/reopen example or drop the command from the checks | open |
| 2026-11-26 | P3 / 28 | ADR audit: ADR 0009 promises a validity bitmap and a mechanical Arrow conversion, the code has `Vec<bool>` validity; decide with P4's batch design (packed validity, or amend the ADR's claim) | open |
| 2026-11-26 | P3 / 28 | ADR audit: ADR 0011 decides a seeded deterministic executor for all simulation concurrency; none exists (tests call `Engine::maintain` or step manual executors). Decide in P3 Phase 30b, where the engine gets its own maintenance driver: build it, or supersede that decision | open |
| 2026-11-26 | P3 / 28 | ADR audit: later ADRs promised "an amendment note on acceptance" on earlier ones (0011, 0012, 0013, 0015, 0016, 0018, 0022, 0030) that was never written; a lint could check that every "amends ADR N" in a new ADR has a matching entry in ADR N | open |
