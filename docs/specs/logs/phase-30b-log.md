# Phase 30b — log

Spec: [phase-30b-self-driving-engine.md](../phase-30b-self-driving-engine.md).

## Spec review

Written and reviewed by the coordinator (the user's instruction for P3), against a read-only
survey of the code at `c922947`. One round.

| # | Finding | Resolution |
| --- | --- | --- |
| 1 | The draft returned a background failure as the stall error's "source"; `Error::WriteStalled` has only `table` and `reason` | A `cause: Option<Box<Error>>` field, listed under "Contract changes" |
| 2 | The draft used `Instant`; the engine's time is `Clock`/`MonoTime`, and waits need `Clock::on_advance` to be deterministic on a test clock | Types changed; the pool registers with `on_advance` |
| 3 | The draft assumed the handover's notification covers every coverage change `wait_until_covered` waits for; not verified | The item lists the notify sites and adds the missing ones |
| 4 | A crash campaign with background threads is not reproducible by seed | The campaign stays under `Manual`; 50 extra seeds run with `Background` |
| 5 | The default changes who does the work in a stall (the committer helps only without an executor) | Stated as a contract change |
| 6 | Items 1–8 edit files Phase 29c regroups | They start after 29c; items 9–12 may start now |

## Implementation notes

