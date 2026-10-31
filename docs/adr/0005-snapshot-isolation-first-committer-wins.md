# 0005. Snapshot isolation with first-committer-wins

- **Status:** Proposed
- **Date:** 2026-10-31
- **Phase / spec:** phase-0 (reference model), phase-2 (engine)
- **Related:** ADR 0003, README open question 7

## Context

The README names snapshot isolation as the initial target and serializable as a later
milestone. The reference model and the engine must implement exactly the same rule, so it
must be precise.

## Decision

- Each transaction reads from `Snapshot.read_ts` taken at `begin`, plus its own uncommitted
  writes (read-your-writes).
- At commit, the transaction **aborts with `WriteConflict`** if any `RowId` in its write set has
  a committed version with `commit_ts > read_ts`. Primary-key uniqueness is validated the
  same way on the PK → `RowId` map.
- Read-only transactions never abort and do not enter the commit section.
- Write skew is **allowed** and covered by tests that assert it can happen, so a later change
  to serializable is visible as a deliberate semantic change.
- Aborts are final. The engine does not retry automatically. Callers retry.

## Alternatives considered

- **First-updater-wins with row locks:** detects conflicts earlier, but adds lock management
  and waits, with the same anomalies.
- **Serializable (SSI):** requires read-set and predicate tracking. Deferred.
- **Read committed:** easy to add later as a per-statement snapshot. Not needed for the
  experiment.

## Consequences

- Validation needs only the write set and the newest committed timestamp per row.
- Long transactions with many writes have a higher abort rate under contention, which is
  measured in Phase 7.
