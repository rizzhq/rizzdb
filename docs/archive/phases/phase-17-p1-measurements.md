# Phase 17 — P1 measurements, findings and review brief

- **Status:** Implemented (2026-11-14; approved by agent judgment, a measurement phase with no
  design: no agent review round, decision log row 27; the user delegated the rest of P1 on
  2026-11-13, decisions in [p1-decision-log.md](../p1-decision-log.md))
- **Plan section:** [`docs/p1-plan.md#phase-17--measurements-and-review`](../p1-plan.md)
- **ADRs:** none
- **Size:** M

## Goal and exit criteria

Measure the P1 engine against the P1 exit criteria and the P0 value hypotheses, record the
findings, and write the brief for the P1 joint review, including every decision taken by agent
judgment.

1. **V1–V4 re-run** on the P1 engine (`rizzdb-experiment v1|v2|v3`, `rizzdb-memory`), 1 M rows,
   against their thresholds (Phase 7 spec) and the last recorded figures (P1 exit criterion 7).
2. **Latency and lock holds** (`latency --seconds 60`, reference and LSM storage) against P1
   exit criterion 4.
3. **Write amplification**: the two dependencies Phase 13b left open (P1 exit criterion 5):
   600 s at 100 commits/s and at 2 M rows (LSM, with checkpoints).
4. **Recovery** loads persisted representations (P1 exit criterion 6), LSM and column tables.
5. **Reads**: LSM against P0 point and range reads (`lsm-reads`).
6. **Correctness**: the 10-minute run, 0 divergences (P1 exit criterion 8).
7. **Larger than memory** (P1 exit criterion 2): the Phase 14 (LSM, with representations) and
   Phase 15 (column) 4× runs are the measurements; no re-run (their binaries differ from
   Phase 17's only by schema evolution, which the 4× workload does not use).
8. **Findings** in `docs/archive/experiments/p1-findings.md`: every P1 exit criterion with its verdict
   and evidence, the open questions; **review brief** `docs/p1-review-brief.md`: what P1
   delivered, the narrowed and amended criteria, the decisions by agent judgment (the decision
   log and the earlier delegated decisions), risks and the P2 candidates.

## Scope

**In:** running existing harnesses once each (release binaries of the Phase 16 close, one run
at a time, no builds meanwhile), the findings and the brief. **Out:** new harnesses, tuning, a
three-run campaign (Phases 13b–16 measured each criterion three times; Phase 17 checks the
final engine once).

## Work items

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | Measurements 1–6 | One run each, figures recorded | Phase 16 closed | Implemented | binaries of `a23d0da`; figures in the findings |
| 2 | Findings and review brief | Exit 7, 8 | 1 | Implemented | commit "Phase 17: findings and review brief" |

## Implementation notes

**Item 1.** All runs from release binaries of `a23d0da` after its definition of done, one at a
time with no build running. V1 41.1× / 36.8× / 27.1×, V2 lag 0, V3 lookup 8.6× at 0.97 %
(falsified; counts 46.8×), V4 1.747; latency holds ≤ 256 µs, `commit()` p99 158 / 219 µs;
write amplification 9.4× at 2 M rows, 58.4× at 100 commits/s; recovery ratios 0.046 / 0.030;
LSM reads 2.6–6.1× the reference (warm); correctness 0 divergences.

**Item 2.** [Findings](../experiments/p1-findings.md), [review brief](../p1-review-brief.md)
and the [decision appendix](../p1-review-decisions.md) (Phases 8–16, collected by an agent
search of the specs, ADRs and results, checked against the decision log).

## Review log

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |

## Retro

- The phase found two things the per-phase measurements had not: V3's lookup ratio fell below
  its threshold at 1 % (the column path improved more than the index's row fetches), and V4's
  ratio rose to 1.75 because the representations grew while the row store shrank. Both are
  recorded, not fixed: Phase 17 measures.
- One run per measurement was enough to answer every criterion; the rate dependence of write
  amplification is the one figure worth a three-run campaign in P2.
