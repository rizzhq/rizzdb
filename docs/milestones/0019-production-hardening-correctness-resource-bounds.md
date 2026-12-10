---
id: MS-0019
title: "Production hardening: correctness, resource bounds & architecture consolidation"
status: done
created: 2026-12-09
closed: 2026-12-10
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

## Outcome

All four exit criteria (`E1`–`E4`) met across 11/11 delivered issues (`ISS-qxqz`, `ISS-5w3w`,
`ISS-8hv1`, `ISS-fee0`, `ISS-zdnj`, `ISS-ky3t`, `ISS-6gqb`, `ISS-0cx5`, `ISS-0rvc`, `ISS-zmzj`,
`ISS-mgeg`), with zero cuts:

- **E1 (Zero reproduced P0/P1 defects) — MET:**
  - `ISS-5w3w`: Direct `bulk_load` hardened under concurrent writers and crashes via `bulk_gate`
    coordination, uniqueness/conflict checking, and durable manifest handoff (`ADR-0051` amended).
  - `ISS-8hv1`: Fixed `RowCache` empty-cache fast-path MVCC coherency race using a `SeqCst`
    Dekker fence handshake with an exhaustive `loom` proof.
  - `ISS-fee0`: Fixed join filter pushdown after `DROP COLUMN`, delete-only commits into dropped
    tables, and 10× `Decimal` scale corruption in `CASE`/`COALESCE`.
  - `ISS-zdnj`: Fixed `JsonShredded` `u64` precision, nested parent paths, float-text parity, and
    `JsonBitmap` overflow tracking.
  - `ISS-ky3t`: Put `.fts` and `.jbm` sidecar indexes under `ManifestV2` online build + catch-up,
    MVCC snapshot reads, boolean projection fixes, and strict error propagation (`ADR-0046` amended).
  - `ISS-6gqb`: Bounded single-statement SQL memory (`QueryMemoryPool`), `Txn` write buffers,
    `IN`-subquery recursion, parameter counts, metadata `TRUNCATE`, type-mismatch handling, and
    cooperative statement deadlines/cancellation.
  - `ISS-0cx5`: Fixed `Database::close` `LOCK` leak and hardened `pgwire` framing, state machine,
    and `BACKUP TO` path confinement.
  - `ISS-zmzj`: Fixed FTS `-ies` over-stemming, explicit prefix stemming, Turkish `İ` folding, and
    non-Latin Unicode tokenization.
  - `ISS-mgeg`: Hardened `rizzdb-events` (fallible queries, `MAX_RANGE_BUCKETS = 100_000`,
    background maintenance, `NotADatabase`-only create), `rizzdb-otel` (SQL-pushed `query_logs`),
    and `rizzdb-demo-shop` (slice-range panic fixes, `RIZZDB_ADMIN_TOKEN`-gated retention, 60 s
    sweeper, 128 KiB OTLP cap, input length caps), plus atomic `DROP TABLE` reclamation.
  - **Closeout-gate (`in-review`) fixes:** Aligned commit `SchemaChanged` check order with the
    normative model (`cf0995c`), added non-zero `CRC32C` protection for Format-4 run headers
    against Hamming-1 bit flips into legacy Format-0 (`42ebb0e`, `ADR-0014` amended), reused
    `recovery::open` directory listings for sidecar orphan sweeps (`cab8f86`), and fixed a
    `--cfg loom` `std::sync::Arc::clone` mismatch in `ddl.rs` (`41722d9`).
- **E2 (Architectural consolidation & crate boundaries) — MET:**
  - Extracted `rizzdb-sql` (`ISS-0rvc`), `rizzdb-server` (`ISS-0cx5`), and shared zero-dep
    bounded `rizzdb-http` (`ISS-mgeg`), expanding the enforced `WORKSPACE_DAG` to 18 crates
    (`ADR-0041` amended) and banning unranked `std::sync::{Mutex, RwLock}` in engine crates
    (`ISS-qxqz`, `ADR-0019` amended).
  - Unified SQL evaluation onto `LogicalPlan` + vectorized execution (`ISS-0rvc`), and brought
    `.fts`/`.jbm` under `ManifestV2` (`ISS-ky3t`).
- **E3 (Production resource bounds & wire/ops safety) — MET:**
  - Bounded SQL, `pgwire`, and `rizzdb-http` memory/frame/time budgets; `Database::close(self)`
    reliably releases the engine and `LOCK`; sealed WAL and report reads open `O_RDONLY`
    (`open_read`); atomic `DROP TABLE` reclaims memory and runs after MVCC horizon advance; all 9
    GitHub Actions SHA-pinned across all 9 workflows with explicit `permissions:`; `demo-shop`
    Dockerfile runs non-root (`USER rizzdb`, UID 10001).
- **E4 (Fast DX & green full verification gate) — MET:**
  - `ISS-qxqz`: Unified `rustix`/`rustls` workspace features, kept `check-closeout.py --changed`
    warm without recompiling upstream crates, parallelized `check-scripts.py` (`<10 s`).
  - **Hosted verification gates (all green):**
    - `nightly.yml` run `48495545192` on `41722d9`: `full` (including 47/47 `loom` tests,
      `clippy --release`, `rustdoc --all-features`, `bench-plain`, `--no-default-features`,
      per-crate checks, doctests, full workspace nextest), `lsm-tiny`, `differentials`, and
      `storage-column` — **4/4 success**.
    - Push workflows on `41722d9`: `CI` (`48495519940`), `Deploy demo` (`48495825062`), `Records`
      (`48495519872`), `Scripts` (`48495519876`) — **4/4 success**; `PG Drivers E2E` (`48492077124`
      on `cab8f86`) — **success**.
    - `Crash campaign` (`48447203172` on `9f5ecab`) — **success** (9m 0s).
- **ADRs amended:** `ADR-0014`, `ADR-0019`, `ADR-0041`, `ADR-0046`, `ADR-0051`.

## Retrospective

- **What went well:** Starting with `ISS-qxqz` (warm `--changed`, unified features, full DAG and
  lock lints) paid off across all 10 subsequent hardening issues. Requiring a 100% green hosted
  `nightly.yml` + `crash-campaign.yml` gate before closing caught 4 real cross-cutting regressions
  that fast CI alone does not run — most notably a real Format-4 header Hamming-1 bit-flip
  integrity bug (`42ebb0e`) and a `--cfg loom` compile break in `ddl.rs` (`41722d9`).
- **Friction & process improvement:** Running multi-iteration closeout fixes after all 11 issues
  were `done` exposed a missing lifecycle state between `active` and `done`. We added milestone
  `in-review` status plus `scripts/records.py milestone review` / `milestone close` (`d948cff`)
  so closeout verification and user sign-off are explicitly tracked. Triaged 1 open suggestion
  (fragile magic seeds in `crash_loop.rs`) into `ISS-0017` (`suggestions: 0 open`).
- **DX / CI / monolith / ADR check:** Workspace DAG (18 crates), lock rules, and 5 ADRs are in
  sync with the code; `scripts/check-scripts.py` is fast (`~4 s` parallel); warm `--pre-push`
  remains ~104 s (target `≤ 75 s`), which `MS-0009`'s test-tier overhaul (`ISS-0072` /
  `.config/nextest.toml`) will address directly.
- **Recommendation:** Proceed straight to `MS-0009` (`Verification gaps closed`) — no extra
  cooldown needed after a dedicated hardening and consolidation milestone.

