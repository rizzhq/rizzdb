# P2 decision log (delegation of 2026-11-14)

The user delegated P2 on 2026-11-14 ("let's do ideally the whole of P2 in this session, unless
there is a major blocker; the same rules on judgment as before"). Every decision taken by agent
judgment under this delegation is listed here, one row each, with where it is recorded in
detail. The user's own decisions are D1–D5 in the [P2 plan](p2-plan.md#decisions-the-user-2026-11-14).

The agent stops and asks only for:
- a machine larger than `c3-standard-4-lssd`;
- spending above ≈ $5 at once or ≈ $20 for P2 in total on GCP;
- deleting anything in GCP.

| # | Date | Phase / item | Decision | Why | Recorded in |
| --- | --- | --- | --- | --- | --- |
| 1 | 2026-11-14 | infra | Sessions reach GCP only through a Cloud Run gateway (`scripts/bench/gateway`) keyed by a network secret of the Claude environment `nexdb`; the gcloud MCP tool is a fallback | The user did not want "always allow" on the GCP connector; GitHub Actions minutes were exhausted; the gateway limits machines, concurrency and launches per day | [bench-gcp.md](bench-gcp.md) |
| 2 | 2026-11-14 | 18 / spec | Phase 18 measures the P1 engine without changes; operations the API cannot express are emulated in the client and named | The baseline must describe the engine P2 starts from; the emulation list is the gap list | Phase 18 spec |
| 3 | 2026-11-14 | 18 / spec | Phase 18 spec approved by agent judgment after one agent review round (18 findings, all resolved in the spec's Review log); no second round | The fixes were local clarifications and rules, not a redesign |  Phase 18 spec |
| 4 | 2026-11-14 | 18 / spec | Latency, write-amplification, read and recovery runs stay on `SimVfs`; only `commit-disk`, `eshop` and `eshop-analytics` run on the real disks; no real-disk 4× run and no manifest-install timing in Phase 18 | Write amplification is a byte ratio; the latency/read runs give the CPU baseline; the 4× run tests memory bounds (P1 measured it; Phase 27 re-runs it); the install is replaced in Phase 26 | Phase 18 spec, "Where each command runs", Scope |
| 5 | 2026-11-14 | 18 / spec | P2 exit criterion 4's factor is against DuckDB with one thread (NexDB is single-threaded); 10 M lines in Phase 18, 50 M after Phase 25 | A like-for-like comparison of the scan; 50 M would measure the one-batch materialization | Phase 18 spec, "Analytics comparison" |
| 6 | 2026-11-14 | 18 / spec | Target rules for P2 exit criteria 1–4 and 6 fixed before the baseline runs | Targets set after seeing the data would be fitted to it | Phase 18 spec, "Targets" |
| 7 | 2026-11-14 | 19 / spec | Full-state `.tbl` checkpoints stay (only format 1, manifest v1, the P0 upgrade and `MirroredDurable` go) | They persist the reference authority, the test oracle that the crash loop and the differentials reopen; removing them would remove those tests (the architecture review listed them as legacy) | Phase 19 spec, exit 2 |
| 8 | 2026-11-14 | 19 / spec | The catalog `Arc` snapshot moves from Phase 19 to Phase 21 | The authority map and `last_mutation` share the `Store` lock with the catalog and move with the `Authority` split; doing it twice is waste | Phase 19 spec, Scope |
| 9 | 2026-11-14 | 19 / spec | Phase 19 spec approved after one review round (9 findings, 2 high): `MirroredDurable` and the legacy fixtures stay as `nexdb-log` test support; legacy formats are refused, never deleted; `TestHooks` is `#[doc(hidden)] pub` (not a cargo feature) | The log crate's recovery tests cover behaviors no engine test does; `bootstrap` would delete unrecognized P0 data; the bench sets two hooks | Phase 19 spec |
| 10 | 2026-11-14 | 20 / spec | Group commit by flat combining under the one commit section (fsync outside it, publication by whoever holds the section, draining acquisition for every other holder); torn-group recovery in the last WAL segment; the commit section stays an unfair `std::sync::Mutex`; ADR 0023 accepted after two review rounds (12 + 7 findings; WAL format 3 with `synced_through` for torn groups; drainers sync themselves) | Keeps today's ownership of the section's state and today's quiescent view for checkpoints, DDL and installs; a FIFO lock would break ADR 0016's maintenance priority | ADR 0023, Phase 20 spec |
