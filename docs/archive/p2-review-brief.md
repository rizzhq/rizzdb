# P2 review brief

For the joint review of P2 (the user approved the P2 plan with decisions D1–D5 on 2026-11-14 and
delegated the rest of P2 to agent judgment the same day). This brief says what P2 delivered, the
verdict on each exit criterion, every decision taken under the delegation, the risks, the items
left for P3, the process notes and the spend estimate for the user's billing check. Evidence:
[P2 findings](experiments/p2-findings.md), [Phase 27 results](experiments/phase-27-results.md)
and the phase results they link; every decision is in the [P2 decision log](p2-decision-log.md)
(rows 1–46).

## What P2 delivered

- **Measurement host and e-shop benchmark** (Phase 18): GCE `c3-standard-4-lssd` Spot VMs
  created per run through a Cloud Run gateway (D1, row 1); `rizzdb-bench eshop` (checkout, carts,
  price and stock changes, filtered facets, order history, analytics) with a DuckDB 1.1.3
  comparison; the baseline and the targets ([results](experiments/phase-18-results.md)).
- **Engine decomposition and legacy removal** (Phase 19): `lib.rs` split, test hooks separated,
  WAL and manifest format 1, the P0 upgrade and `MirroredDurable` removed from the engine (D2;
  full-state checkpoints kept for the oracle, row 7).
- **Commit pipeline** (Phase 20): group commit by flat combining, three watermarks, durability
  modes, WAL preallocation on by default for real files (ADR-0023; rows 10, 12).
- **Narrow `Authority`** (Phase 21): `TableReader`, `ApplySink`, `DurableComponent`, `Gc`; commits
  apply to touched tables only; lazy and batched LSM reads; streaming scans (ADR-0024).
- **Keys and types** (Phase 22): memcomparable keys, composite primary keys, `Decimal`, `Date`,
  `Timestamp` through one dispatch point, partial-column updates (ADR-0025–ADR-0027).
- **Ordered secondary indexes** (Phase 23): unique, range and composite, online builds, drops
  (ADR-0029–ADR-0030).
- **Facets v2** (Phases 24, 24b): dirty only on change, exact filtered counts in one engine
  call, bitmap or scan chosen by selectivity, indexes over several columns, numeric bands
  (ADR-0031–ADR-0033).
- **Column format v2 and the vectorized scan; projections retired** (Phase 25): typed,
  compressed column runs, the no-merge scan, late materialization, typed kernels, the batched
  column fetch; resident projections retired under D4 (ADR-0034–ADR-0035).
- **Operations base** (Phase 26): manifest edit log, change-driven storage policy, directory
  lock, owned sessions and engine close, online backup (ADR-0036–ADR-0040).
- **The bounded Q3 item** (Phase 27a): a GCP profile of Q3 and one fix, a code-domain filter in
  the FOR unpack loop (`0766432`, 389 changed lines): Q3 3.16 × → 2.37 × DuckDB (rows 44(a), 45).

## P2 exit criteria

| # | Criterion | Verdict | Key figure (median of `p27-p2-1..3` unless named) |
| --- | --- | --- | --- |
| 1 | E-shop commit throughput and p99 | **Met** | 1 341 commits/s (≥ 72); checkout p99 at half load 4.514 ms (≤ 10 ms), Phase 18's protocol |
| 2 | Group commit ≥ 4× W1→W16, bounded `commit()` | **Met** | 4.47 × NVMe, 6.79 × pd; max commit 38.6 ms (< 100 ms) |
| 3 | Filtered facets within target; price/stock leave other facets clean | **Met** | facet p99 14.643 ms (≤ 338 ms); five facets 0 dirty inserts |
| 4 | Analytics within 3 × DuckDB (one thread), 10–50 M lines | **Met** at 10 M and 50 M | 10 M Q2 2.77 ×, Q3 2.37 ×; 50 M Q2 2.84 ×, Q3 2.43 ×; results equal |
| 5 | Composite PK, unique/range indexes, decimal/date/timestamp in model, differentials and crash loop with DDL | **Met** | definition of done at the measured tree; crash campaign 300 / 300 |
| 6 | Write amplification follows change at every rate | **Met** (equal-work protocol, the user's, row 38; joint review, row 48) | `r` 4.159 (≤ 10), rates 0.9995 ×; from `p26-post-1..3` (decision 17) |
| 7 | No regression of P1 criteria 1, 3, 4, 6, 8; P1 2 for order tables with indexes | **Met, with a proxy** (P1 2, decision 16) **and a restatement** (P1 3, row 37(a)) | holds ≤ 128 µs, `commit()` p99 88.1 / 91.2 µs, recovery ratio ≤ 0.029, 0 divergences, `ltm` within bounds ×6 |

Every GCP-measured gate is met in its decision-grade form; no P2 criterion is missed. Details,
the misses of individual phases and the open findings are in the
[findings](experiments/p2-findings.md).

## Narrowings and proxies (decide whether to accept)

1. **Criterion 6 — the equal-work protocol** (row 38, the user's choice). The gate reads two
   rates with fixed checkpoint and `gc()` counts; P1's 600-s protocol at 100 commits/s still reads
   15.47 × with debt (reported only). **Decided at the joint review (row 48): plain Met, not a
   narrowing.**
2. **Criterion 7, P1 2 — a proxy** (decision 16, row 44(c)): the `big` table with a bitmap and an
   ordered index stands in for "order tables with secondary indexes"; no orders-shaped run exists.
   **Accepted by the user (row 49): Met, with a proxy; the orders-shaped run goes to P3 Phase 28.**
3. **Criterion 7, P1 3 — restated** (row 37(a)): with projections retired, the forced column
   query is `TableColumns`; bitmap indexes keep Phase 11's narrowing.
   **Accepted by the user (row 50): Met, restated.**
4. **Criterion 6 read from Phase 26's runs** (decision 17, row 46(b)): 27a/2 changed only the
   read and scan path. **Accepted by the user (row 51); `p2-wa` is not run.**
5. **Criterion 1 ran without an executor and without preallocation** (decision 7, row 44(f)),
   as Phase 18 did. **Accepted by the user (row 52)**; the same run with both goes to P3 with the
   checkout tail.

## The user's own decisions

| Ref | Decision | Recorded in |
| --- | --- | --- |
| D1 | Measurement host: a separate GCP project used only for RizzDB, its own service account, a budget alert | [P2 plan](p2-plan.md#decisions-the-user-2026-11-14) |
| D2 | No compatibility: P0, format 1 and full-state checkpoints deleted (Phase 19) | P2 plan |
| D3 | P3 query engine: our own design, inspired by DataFusion, Arrow and DuckDB, with a comparison | P2 plan |
| D4 | Resident projections retired if the Phase 18 and Phase 25 measurements support it | P2 plan |
| D5 | Scope approved: refactoring and the workload's necessary features; SQL, joins, server in P3 | P2 plan |
| Row 33(a) | D4's precondition missed on GCP; **the user chose "A10c, then measure again"** | decision log row 33 |
| Row 38 | **The user chose protocol (b), equal work, for criterion 6** | decision log row 38 |

The user also gave the billing figure in row 25 and set the delegation's limits: the agent asks
before a machine larger than `c3-standard-4-lssd`, spending above ≈ $5 at once or ≈ $20 for P2,
or deleting anything in GCP (decision log preamble). None was reached in P2.

## Decisions taken by agent judgment

**Joint review (2026-11-26):** the user decided rows 14(c), 30, 33(c)/34(b)/40(c), 41, 43(b)–(c) and
44(b) one by one (decision log rows 57–62) and accepted every other row below as recorded (row 62(b)).

Every row of the [decision log](p2-decision-log.md), taken by the coordinator except the parts
named above as the user's. "Spec" means that phase's spec; "results" its results file.

| # | Phase | Decision | Reason, short | Recorded in |
| --- | --- | --- | --- | --- |
| 1 | infra | GCP only through a Cloud Run gateway keyed by a network secret | no "always allow" on the GCP connector; the gateway limits machines and launches | [bench-gcp.md](../bench-gcp.md) |
| 2 | 18 | Measure the P1 engine unchanged; emulate what the API cannot express | the baseline must describe P2's start; the emulations are the gap list | Phase 18 spec |
| 3 | 18 | Spec approved after one review round (18 findings) | fixes were clarifications, not redesign | Phase 18 spec |
| 4 | 18 | Latency, WA, read and recovery runs stay on `SimVfs`; only commit, e-shop and analytics on real disks | byte ratios and CPU baselines are host-independent | Phase 18 spec |
| 5 | 18 | Criterion 4 against DuckDB on one thread; 10 M, then 50 M after Phase 25 | like-for-like with a single-threaded engine | Phase 18 spec |
| 6 | 18 | Target rules fixed before the baseline runs | targets after the data would fit the data | Phase 18 spec |
| 7 | 19 | Full-state `.tbl` checkpoints stay | they persist the test oracle the crash loop reopens | Phase 19 spec |
| 8 | 19 | Catalog `Arc` snapshot moved to Phase 21 | it shares the `Store` lock with the authority split | Phase 19 spec |
| 9 | 19 | Spec approved; `MirroredDurable` and fixtures stay as test support; legacy refused, never deleted | recovery tests need them; never delete unrecognized data | Phase 19 spec |
| 10 | 20 | Group commit by flat combining under one section; WAL format 3; ADR-0023 | keeps the section's ownership and maintenance priority | ADR-0023, Phase 20 spec |
| 11 | 21 | Spec approved, ADR-0024: `Authority` split, `TableProbe` with marker check, counter gates | removes the O(tables) apply and the bypass; counters over estimates | ADR-0024, Phase 21 spec |
| 12 | 20 | WAL preallocation on by default; `commit-disk` with an executor; close on `p20-commit-2..4` | `sync_data` p50 −66 %; run 1's stalls were a bench without an executor | [phase-20-results.md](experiments/phase-20-results.md) |
| 13 | 22 | Spec approved after two rounds; ADR-0025–ADR-0027 (keys, types, patches) | rounds found replay holes, resolved | ADR-0025–ADR-0027, Phase 22 spec |
| 14 | 21 | Closed with three misses kept (key range, random `multi_get`, p50s at higher load) | targets not moved; each has a counter-backed mechanism | [phase-21-results.md](experiments/phase-21-results.md), note 35 |
| 15 | 23 | Spec approved after two rounds; ADR-0029–ADR-0030 (ordered indexes, online build) | rounds found build and elision holes, resolved | ADR-0029–ADR-0030, Phase 23 spec |
| 16 | 22 | Closed with four exit 8 misses kept; a pre control run on the new kernel | the control separates image from code (≈ $0.4) | [phase-22-results.md](experiments/phase-22-results.md), note 55 |
| 17 | 23 | Item 8 before 7b; completion flag split from `Backfilled`; two deviations accepted | a failed unique build must drop its index | Phase 23 notes 9–10, ADR-0030 |
| 18 | 23 | Closed with the paced history p50 miss (2.15 ×) kept | main gates met widely; the miss has the expected mechanism | [phase-23-results.md](experiments/phase-23-results.md), note 21 |
| 19 | 24 | Spec approved, ADR-0031–ADR-0032; multi-column and bands split to 24b | the full draft was above size L | Phase 24 spec |
| 20 | 24 | Pre measured with the `facet-sel` sweep as built (128 MiB cache) | cache and table size match the e-shop | Phase 24 notes 1–2 |
| 21 | 24 | Selectivity fractions keyed by fetch source (0.7 / 0.002) | keying by storage alone regressed row tables | Phase 24 note 11, ADR-0032 |
| 22 | 24 | A tiny-settings failure was a test bug; the orphan leak to Phase 25 | no commit lost; cleanup rules belong to Phase 25 | Phase 24 note 12 |
| 23 | 24 | Closed with the closed-loop price-band dirty-insert miss kept | more work done, not more per change; prefer per-op gates | [phase-24-results.md](experiments/phase-24-results.md), note 13 |
| 24 | 24b | Spec approved, ADR-0033; above L, not split; cut rule; per-op gates | a split needs a second pre/post pair (≈ $3) | Phase 24b spec, ADR-0033 |
| 25 | P2 cost | Spend estimates were ≈ 7 × too high; report from billing, ≈ $0.06 a run | the user compared claims with the billing console | billing (user), Phase 21–24 results |
| 26 | 24b | `facets-multi` suite; roots/op read rounded; a load-sensitive test noted | no gateway change for one flag | Phase 24b note 1 |
| 27 | 24b | Closed with two small misses kept (facet_global p50, 1 % lookup) | inside run spread; a local check settles (a) | [phase-24b-results.md](experiments/phase-24b-results.md) |
| 28 | 25 | Spec approved after four rounds; ADR-0034; split 25a/25b; D4 as written; Q2 model; cut rule | Q2's margin was thin; D4 is conditional by its wording | Phase 25 spec, ADR-0034–ADR-0035 |
| 29 | 25a | A0 escalation: a typed kernel added to A9; review fixes; A3 pushed unreviewed then checked | measuring before format work kept criterion 4 decidable | Phase 25 notes 1–5 |
| 30 | 25a | Cut checkpoint fired: A8 (RLE) to P3, A7's DICT `select` and A9's MIN/MAX cut | the list applied as written; gate-carrying items kept | Phase 25 notes 6–9 |
| 31 | 25a | A9's local gate recorded as missed; amortized re-base of the kernel's slots | the VM cannot settle 1.6 ns; A10 on GCP is authoritative | Phase 25 note 11 |
| 32 | 25a | A10's local miss fixed by a bounded item A10b; column fraction 0.02 | the costs were implementation, not design | Phase 25 notes 12–13 |
| 33 | 25a | (a) the user chose A10c; (b) A10c; (c) one 0.35 fraction; (d) 50 M EMFILE fixes, fd bound to P3 | the user owns D4; the fd bound is a design question | Phase 25 note 14 |
| 34 | 25a | Q3 3.02 × recorded as a miss; D4 precondition met; row 27 closed | the gate was fixed before the runs | [phase-25-results.md](experiments/phase-25-results.md) |
| 35 | 25b | Bench rewired in B1/B2; projection types kept until B4; refusal before any write | keeps the tree green between items | Phase 25 notes 15–16 |
| 36 | 25b | Broken `rep` is `Invalid`; CRC-valid undecodable frame is corruption; data dirs never deleted | never delete older data, never read corruption as a tear | Phase 25 note 18 |
| 37 | 25b | P1 criterion 3 restated; saturation test bound; identifier rule; catch-up bound to P3 | the old wording named a deleted path; progress bounds count progress | Phase 25 note 19 |
| 38 | 26 | **The user chose protocol (b), equal work, for criterion 6** | an agent may not change a protocol after data | Phase 26 spec |
| 39 | 26 | Spec approved after three rounds; ADR-0036–ADR-0040; overlap ratio chosen by simulation | no design flaw survived; no default before code | Phase 26 spec |
| 40 | 25b | Closed with Q3 3.14 × kept; bounded Q3 item added to Phase 27; ADR-0035 accepted | Q3 missed in two phases and criterion 4 is gated in 27 | [phase-25b-results.md](experiments/phase-25b-results.md) |
| 41 | 26a | Cut rule fired: hard links, `backup-pd`, `Session::read_at`/`sync` cut | the list was ordered for this; cutting done work saves nothing | Phase 26 decision 11, note 26 |
| 42 | 26b | Crash backup stream opt-in in the library, on in campaigns; WAL tail trim to P3; a test race fixed | keeps pinned paths; trim is not a correctness issue | Phase 26 notes 59, 61, 64 |
| 43 | 26 | Closed: bench race fixed and rerun; point-read 1.261 × and 1.114 × accepted; settle points to P3 | no gate moved; each miss has a P3 item | [phase-26-results.md](experiments/phase-26-results.md), notes 73–75 |
| 44 | 27 | Spec approved; GCP prediction line 2.8 ×; 50 M gated; `ltm` proxy; reuse `p26-post`; no gateway change; Phase 18's half-load protocol; cap $4.0 | a GCP gate needs a GCP prediction; no protocol moves after a run | Phase 27 spec, decisions 5, 13–19 |
| 45 | 27a | Lever L1 chosen and landed (predicted 2.40 ×, measured 2.41 ×); `scan-costs` on directory copies | the only lever clearing 2.8 × with margin; copies keep the lock rule | Phase 27 notes 1–2 |
| 46 | 27b | Every Phase 27 gate met; criterion 6 from `p26-post`; campaign order deviation accepted; half-load tail reported | the spec's rules allow both; a rerun adds cost, not evidence | Phase 27 notes 4–5 |

## Risks

- **Thin margins.** NVMe group commit at 4.35 × in one run (gate 4 ×); Q2 at 2.84 × (50 M) and
  2.86 × in one run, against 3 ×. A slower image or neighbour could tip either.
- **One host type.** Every decision-grade figure is from `c3-standard-4-lssd` with an unpinned
  image (kernel recorded per run, row 16); nothing is measured on consumer or other enterprise
  disks.
- **The half-load checkout tail** (p99.9 38–87 ms, max 179–193 ms, service time) is unexplained;
  the user moved its investigation to P3's Phase 28, with the production configuration (row 53).
- **The proxy and the narrowing** above: no orders-shaped larger-than-memory run; P1's
  time-based write-amplification protocol still reads 15.47 ×.
- **Liveness and resource bounds open for P3:** the LSM's open fds (needs a raised `ulimit -n`
  at 50 M lines), the index-attach catch-up under saturation, the exported WAL tail.
- **Single-thread engine:** criterion 4 is against DuckDB on one thread (row 5).
- **Spend** is from billing: 127.50 Kč (≈ $5.6) for P2 (below).

## Open P3 items

| Item | From | Note |
| --- | --- | --- |
| LSM open-fd bound | row 33(d) | one fd per run, ≈ 24 per million lines; an fd cache or coalescing small runs; needs an ADR |
| Index-attach catch-up bound | row 37(d) | the catch-up bounds rounds, not work; bound it by time or queued work, then finish under the handover's blocking step |
| WAL tail trim of exported backups | row 42(b) | one 4 MiB preallocated segment per backup without a checkpoint (111 → 190 MB over 20 backups locally) |
| Engine settle points | row 43(e) | `maintain_storage` cannot tell idle from busy (`CompactStep::Busy`); close abandons a multi-step compaction |
| Point-read memtable bound | row 43(c) | point read p50 1.261 × with ≈ 20 × larger memtables; a bound or a faster large-memtable lookup |
| Row build, query layer's fixed cost | rows 14(a), 16, 18, 23, 28(f) | keyed and range reads, light history; with the P3 query engine (D3) |
| RLE and the per-entry DICT `select` | row 30(a) | cut from Phase 25 |

## Process notes

- **Per-operation gates** (row 23): where closed-loop throughput changes, absolute counts over a
  fixed window mislead; prefer gates per operation (applied from Phase 24b).
- **The 50-consecutive-runs rule** (row 37): the rule for a replaced load-sensitive test cost
  about 10 h per series. **Proposed cheaper equivalent:** the test alone under synthetic load,
  plus a few full workspace runs. **Adopted by the user (row 54)** as a standing rule in
  [development-process.md](../development-process.md#definition-of-done-every-push-to-main).
- **Phase 25a retro:** measure the gate's ratio where the gate is read before the post runs
  (local 2.34 ×, GCP 3.02 ×); escalations to named costs worked better than levers but doubled
  Part A's items; a single constant serving two paths leaves a known miss; long loads need an fd
  and memory check at the target scale.
- **Phase 25b retro:** name every workload difference a deletion causes; do not read a quantized
  figure from single runs; state a millisecond timer's resolution in the gate; deletion phases are
  cheap to measure and costly to test (the 50-run rule took about 10 h).
- **Phase 26 retro:** a single pre run cannot carry a 1.2 × gate on a paced latency (run the pre
  at least twice); a bench settle must wait for the engine, not the queue; a diagnostic run
  between the two halves paid for itself; the equal-work protocol worked (both rates within
  0.05 %).
- **Spend tracking** (row 25): early estimates were ≈ 7 × too high; spend is reported against
  billing where available, and as an estimate otherwise.

## Spend

**From billing** (the user, 2026-11-25; decision log row 47): the billing report for November
2026 (2026-11-01 to 2026-11-30, read on 2026-11-25) shows **127.50 Kč** in all, with 0 savings
and 0 tax: Compute Engine 118.37, Networking 7.42, Cloud Storage 1.03, Cloud Run 0.57, Artifact
Registry 0.11. Every P2 gateway run is in November (the first, `p18-baseline-1`, on
2026-11-14), so this is P2's GCP spend through Phase 27: **≈ $5.6** at row 25's rate
(77.5 Kč ≈ $3.4), under the user's ≈ $20 limit.

| Part | Basis | $ |
| --- | --- | --- |
| **P2, from billing** | November report, 127.50 Kč | **≈ 5.6** |
| P2, the earlier estimate | Phases 18–26 ≈ 5.9–10.0, Phase 27 ≈ 0.81 all-in ([results](experiments/phase-27-results.md#spend-exit-5)) | ≈ 6.7–10.8 |

The estimate was ≈ 1.2–1.9 × too high: the all-in rate of ≈ $0.26 an hour overstates the cost
of the later phases. Compute rose from 45.4 Kč (through 2026-11-17, row 25) to 118.37 Kč for
≈ 28 further machine-hours, ≈ 2.6 Kč (≈ $0.11) an hour. This report is filtered to the
bench project only (the user). Row 25's figures through 2026-11-17 (Cloud Run 14.8, Artifact
Registry 6.1, Cloud DNS 4.0, KMS 0.8 Kč) were not filtered and most likely included the user's
other projects, so row 25's 77.5 Kč overstated P2's spend; 127.50 Kč is P2's own.

## For the final review

**Joint review status (2026-11-26):** every item below is decided (decision log rows 47–62). The
P3 draft's open questions 1–3 are decided (rows 63–65); questions 4–10 and the independent
reviews in `docs/reviews/` go to a separate P3 planning session.

1. **Accept or reject the narrowings and the proxy** above (criterion 6's protocol is the user's
   own; criterion 7's P1 2 proxy and P1 3 restatement are agent decisions). **Decided (rows 48–52).**
2. **The proposal to replace the 50-consecutive-runs gate** with the test alone under synthetic
   load plus a few full runs (row 37). **Adopted (row 54).**
3. **The `scan-costs` directory-copy workaround** (row 45(c)): the Q3 replica copies the data
   directory (`<dir>.wb65536`, `<dir>.wb64`) because Phase 26's directory lock refuses three
   engines on one directory; bench only, accepted by the coordinator. **Accepted by the user (row 56).**
4. **Billing must be checked** against the estimate above. **Done (rows 47): 127.50 Kč, ≈ $5.6.**
5. The open P3 items and the half-load checkout tail, for the P3 plan. **Placed by the user: rows 53 (tail, Phase 28) and 55 (engine items, Phases 29 and 31).**
