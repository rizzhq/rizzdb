---
id: MS-0019
title: "Production hardening: correctness, resource bounds & architecture consolidation"
status: in-review
created: 2026-12-09
---

# MS-0019 — Production hardening: correctness, resource bounds & architecture consolidation

## Goal

Close every confirmed data-safety, wrong-result, MVCC-coherency, crash/abort, memory-budget,
public-API, wire-protocol, and ecosystem defect surfaced by the three independent 2026-12-09
reviews ([Astra](../reviews/2026-12-09-astra.md), [Fable](../reviews/2026-12-09-fable.md),
[Carbon](../reviews/2026-12-09-carbon.md)), and bring the rapid feature layer (direct `bulk_load`,
sidecar `.fts`/`.jbm` indexes, `JsonShredded`, SQL evaluation, `pgwire`, HTTP servers) under the
same architectural contracts as the verified transactional core — before entering the verification
campaign in `MS-0009` and scaling work in `MS-0010`.

## Exit criteria

- **E1 (Zero reproduced P0/P1 defects):** Every reproduced data-corruption, wrong-result,
  uniqueness, MVCC-leak, crash/abort, memory-budget, public-API, and protocol defect from the
  three 2026-12-09 reviews (`ISS-5w3w`, `ISS-8hv1`, `ISS-fee0`, `ISS-zdnj`, `ISS-ky3t`,
  `ISS-6gqb`, `ISS-0cx5`, `ISS-0rvc`, `ISS-zmzj`, `ISS-mgeg`) is fixed with deterministic
  regression tests in the fast tier (`tests/fast` / `tests/suite`).
- **E2 (Architectural consolidation & crate boundaries):**
  - SQL evaluation is unified onto a single typed `LogicalPlan` + vectorized execution path and
    isolated into `rizzdb-sql` (`ISS-0rvc`).
  - `.fts` and `.jbm` sidecar indexes live under `ManifestV2` and online build + catch-up
    (`ISS-ky3t`).
  - `pgwire` server is extracted into `rizzdb-server` cleanly above the embedded `rizzdb` facade
    (`ISS-0cx5`).
  - The three copy-pasted HTTP/1.1 servers (`otel`, `events`, `demo-shop`) share one bounded
    `rizzdb-http` crate (`ISS-mgeg`).
  - `cargo xtask check-disallowed` enforces the complete workspace crate DAG and bans unranked
    `std::sync::{Mutex, RwLock}` in engine crates (`ISS-qxqz`).
- **E3 (Production resource bounds & wire/ops safety):** No single SQL statement, `pgwire` frame,
  or HTTP request can abort the process, bypass `QueryMemoryPool`, run indefinitely without a
  deadline/cancellation, or write arbitrary server paths (`BACKUP TO`); `Database::close(self)`
  reliably releases the engine and `LOCK`; sealed WAL segments open `O_RDONLY`; CI actions are
  SHA-pinned with explicit `permissions:` and the demo container runs non-root.
- **E4 (Fast DX & green full verification gate):** `scripts/check-closeout.py --changed` runs
  without recompiling upstream crates after `--workspace`, `scripts/check-scripts.py` runs in
  parallel under 10 s, release builds of `rizzdb` and `rizzdb-demo-shop` share unified
  `rustix`/`rustls` features (`ISS-qxqz`), and the closing commit passes a green full `nightly.yml`
  matrix (`full`, `lsm-tiny`, `differentials`, `storage-column`).

## Protocol

- **Order of work:** Start with `ISS-qxqz` (DX & tooling speedups and static lints) so every
  subsequent hardening issue runs on the fast loop; then work through P0 correctness/safety issues
  (`ISS-5w3w`, `ISS-8hv1`, `ISS-fee0`, `ISS-zdnj`, `ISS-ky3t`, `ISS-6gqb`, `ISS-0cx5`) followed by
  P1 consolidation and ecosystem hardening (`ISS-0rvc`, `ISS-zmzj`, `ISS-mgeg`).
- **Regression proof:** Every fixed review finding carries a deterministic test reproducing the
  exact failure mode (row and column storage where applicable) in `tests/fast` or `tests/suite`,
  keeping each test well under the 1 s fast-tier budget (`docs/testing.md`).
- **ADRs:** Record/amend ADRs in the same commit for lasting crate/contract decisions (`ADR-0041`
  full DAG + new crates `rizzdb-http`/`rizzdb-server`/`rizzdb-sql`, `ADR-0051` `bulk_load`
  conflict contract, `ADR-0046`/`ADR-0036` sidecar lifecycle, SQL `LogicalPlan` boundary).
- **Closeout gate:** Milestone close requires a green hosted `ci.yml` AND a green hosted
  `nightly.yml` run on the closing commit, plus `scripts/crash-campaign.py` for durability/recovery
  edits.

## Scope

In: `ISS-qxqz`, `ISS-5w3w`, `ISS-8hv1`, `ISS-fee0`, `ISS-zdnj`, `ISS-ky3t`, `ISS-6gqb`, `ISS-0cx5`,
`ISS-0rvc`, `ISS-zmzj`, `ISS-mgeg`.
Out: Heavy verification infrastructure (randomized SQL differential generator, `cargo-fuzz`,
multi-writer crash campaigns, `.config/nextest.toml` tier overhaul, `ISS-0017`/`ISS-0043`/
`ISS-0051`/`ISS-0072`/`ISS-0080` — all in `MS-0009` immediately after) and scaling features
(`MS-0010`).
