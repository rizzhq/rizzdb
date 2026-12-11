# Suggestion box

Friction and improvement ideas noticed while working: in the process, the tooling, the tests, the
instructions, or small things in the code (a name, a doc, a test seam). Add an entry as soon as
you notice something (`scripts/records.py suggest ISS-XXXX "What happened, what it cost, what
would avoid it"`), and do not fix it outside your issue's scope.

What does not belong here: a defect, a missing feature or a performance idea for the engine.
File those as an issue (`scripts/records.py issue new`), with no milestone or with the one it
belongs to.

**Form.** One entry is one list item under `## Open`: the date, in parentheses the issue it was
found in (or what else gives the context), then the text. The text says what happened, what
it cost, and what would avoid it. It may wrap; indent continuation lines by two spaces.

```markdown
- 2026-12-04 (ISS-0069): What happened and what it cost; what would avoid it.
```

**Triage at milestone close or ≥ 5 open entries**
([process](development-process.md#delegation-and-the-users-checkpoints)): each issue-close report
still includes a 1-line `Friction / suggestions:` line (entries added, or `none`), and
`scripts/records.py check` prints the current open count. Full triage runs at milestone close or
once 5 or more open entries accumulate (whichever comes first): the coordinator proposes a
disposition for each open entry (an issue, a change of the process or the tooling, merging it with
another entry, or dropping it with a reason), and the user decides. The commit that applies the
decisions deletes those entries and names in its message where each one went. An entry that stays
open stays here. The git history holds the closed entries, and the entries up to the first triage
are in [archive/suggestions-2026-11.md](archive/suggestions-2026-11.md).

## Open

- 2026-12-10 (ISS-0072): Fresh cloud devboxes lack preinstalled mold/lld (requiring manual apt-get install mold to reach the 2-vCPU + mold budgets in docs/testing.md), and scripts/check-scripts.py flags 3 pre-existing Python test modules >= 1.0 s (compare_test.py 3.97 s, gce_startup_test.py 2.32 s, demo_measure_test.py 1.16 s); preinstalling mold in env-setup and converting subprocess-heavy cases in those 3 script tests to in-process calls would avoid both.
- 2026-12-10 (ISS-a1d5): check-closeout.py classifies --fast/--pre-push runs as (warm) whenever target/debug exists, even when editing a root crate like rizzdb-core triggers ~80s of test/doctest recompilation and emits a false-positive warm budget warning
- 2026-12-10 (ISS-mgj2): AGENTS.md watch-ci instruction ('then stop calling tools so this session wakes when it finishes') reads as blocking between issues during multi-issue milestone runs; clarify that multi-issue sessions should continue optimistically with the next issue while watch-ci.py runs in the background, only stopping when no further local work remains or on exit 1.
- 2026-12-10 (ISS-0043): Under full parallel nextest load on cloud VM ext4 disks, fsync-heavy StdVfs tests (vfs_contract::std_vfs_export_copies, vfs_contract::std_vfs_meets_the_contract) and facade_and_server::embedded_wal_preset intermittently spike to 1.0-2.5 s in [profile.ci]; trimming redundant sync iterations in vfs_contract or moving multi-fsync StdVfs matrix cases to tests/slow would eliminate false >= 1.0 s pre-push warnings.
- 2026-12-11 (ISS-0017): Cloud devbox run_command enforces a hard 600 s wall-clock timeout per command regardless of NotificationTimeoutSeconds, killing local full-matrix check-closeout.py mid-way through uncapped debug nextest --workspace (~18-20 min on 2 vCPUs) and requiring manual per-package/tier splits; splitting nextest (workspace) in check-closeout.py or documenting --fast + hosted nightly.yml for 2-vCPU cloud VMs would avoid repeated 600 s kills.
