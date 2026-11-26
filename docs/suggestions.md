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
