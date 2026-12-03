# Phase 18 — Real-disk baseline and e-shop benchmark

- **Status:** Done (2026-11-15; [results](../experiments/phase-18-results.md)). Approved (2026-11-14, by agent judgment after one agent review round with 18
  findings, all resolved below; [P2 decision log](../p2-decision-log.md) row 3)
- **Plan section:** [`docs/p2-plan.md#phase-18--real-disk-baseline-and-e-shop-benchmark`](../p2-plan.md)
- **ADRs:** none (measurement and harness phase)
- **Size:** M

## Goal and exit criteria

Measure the P1 engine on decision-grade hardware and turn P2's exit criteria into numbers. The
measurements run against a workload shaped like the P2 goal, an e-shop.

1. **Runner suites.** `scripts/bench/gce-startup.sh` runs named suites on the measurement host.
   - Each command's output, wall time, peak RSS and exit code go to the run directory.
   - That directory is uploaded after every command, so a Spot preemption keeps what finished.
   - A failed command does not stop the suite.
2. **fsync gate on `fio`.** The `commit-disk` validity gate decides from the device's raw
   fdatasync p50 (`fio`). The smoke run showed that the old gate (comparing 4 KiB and 16 KiB
   rows) rejects an honest network disk.
3. **`rizzdb-experiment eshop`.** The e-shop data set and the mix below, closed-loop and paced.
   - **Reported per operation:** latency p50 / p99 / p99.9 / max, count, retries, aborts and
     skips.
   - **Reported for the whole run:** operations and commits per second; bytes written per
     commit (all process writes, `/proc/self/io`); the facet indexes' largest dirty sets; and
     representation memory.
   - **Emulations:** every operation the engine cannot express directly is emulated, and the
     emulation is named in the report (exit 7).
4. **Analytics against DuckDB.** `eshop-analytics` loads N order lines into a column-primary
   table and times Q1–Q3. The runner then times the same queries in DuckDB on the same CSV,
   and the two must agree (cross-check values).
5. **Baseline.** The `baseline` suite runs three times on `c3-standard-4-lssd` through the
   gateway; the `analytics` suite runs once. Results are recorded in
   `docs/archive/experiments/phase-18-results.md`. Each criterion's figure is the median of the three
   runs. A run that differs from the median by more than 25 % is reported, and if Spot noise is
   the suspect, a fourth run replaces it.
6. **Targets.** `docs/p2-plan.md`'s exit criteria get numbers by the rules in
   [Targets](#targets).
7. **Gaps listed.** The results name each e-shop operation the P1 API cannot express, and the
   phase that closes it.

## Scope

**In:**
- the harness and suites;
- the fio gate;
- the measurements;
- targets.

**Out:**
- **Engine changes.** Phase 18 measures the P1 engine as it is.
- **Larger machines.** Decision D1: only after a discussion with the user.
- **A DuckDB comparison for OLTP.** DuckDB is not an OLTP engine.
- **A real-disk 4× (larger-than-memory) run.** P1 measured it (Phases 14 and 15). It tests
  memory bounds, which do not depend on the device. P2 re-runs it in Phase 27.
- **The cost of a manifest install.** Phase 26 replaces the install, and its measurement
  belongs with that change. Phase 18's bytes per commit already include the install writes.

## Design

### Where each command runs

| Command | Vfs | Why |
| --- | --- | --- |
| `commit-disk`, `eshop`, `eshop-analytics` | `StdVfs` on the local NVMe (and pd-balanced for `commit-disk` and `eshop`) | Device-dependent: fsync, I/O, page cache |
| `latency` (60 s reference and LSM; 600 s write amplification LSM and column), `lsm-reads`, `recovery` | `SimVfs`, as in P1 | Write amplification is a byte ratio and does not depend on the device. The latency and read runs give the CPU baseline on the measurement host's CPU, comparable with P1's figures |

### E-shop data set

Seeded (`--seed`), scaled by `--products P` (default 200 000). With 8 client threads only the
data set and each thread's sequence of operations are deterministic, not their interleaving.

| Table | Storage | Rows | Columns |
| --- | --- | --- | --- |
| `products` | LSM | P | `id` PK, `brand` (Zipf 1.1 over 200), `category` (Zipf 1.1 over 500), `color` (20), `size` (12), `material` (30), `price_cents` (300..80 000), `price_band` (10 bands), `stock` (50..500), `rating`, `a1..a8`, `name` `Text`, `attrs` `Json` (≈ 300 B) |
| `customers` | LSM | P / 2 | `id` PK, `country`, `name`, `email` |
| `carts` | LSM | P / 10 | `id` PK, `items` `Json` (1–5 `[product, qty]`, products Zipf 1.1), `updated` |
| `orders` | LSM | P initially | `id` PK, `customer` (Zipf 0.8 over the customers), `created` (ms), `status`, `total_cents` |
| `order_lines` | column | 3 P initially | `id` PK (`order * 8 + line`, emulating a composite key), `order_id`, `product`, `category`, `qty`, `price_cents`, `amount` (`qty * price_cents`), `day` |

- **Time:**
  - Initial orders are spread over the 30 days before the synthetic "now" (day 20 000).
  - New orders get "now" plus the elapsed run time, so they fall on day 20 000.
- **Order ids:** a shared counter. A retried checkout takes a new id, so gaps are allowed.
- **Carts:** they belong to cart ids `0..P/10`. A checkout empties its cart and later cart
  updates refill it; a checkout of an empty cart is a *skip*.
- **Indexes:**
  - Facet indexes (bitmap, `create_index`) on `products`: `brand`, `category`, `color`, `size`,
    `material`, `price_band`.
  - `orders.customer` for order history. A bitmap index over P / 2 values stands in for the
    missing ordered index; its memory is reported.
  - Before the warm-up, the driver waits until every index is attached (`wait_for_index`).

### Operations and mix

The client mix, in per cent: checkout 10, cart update 25, price/stock change 5, facet query 35,
global facet 5, order history 20. Analytics is not in the client mix: one dedicated thread runs
it back to back and it is reported separately.

| Operation | What it does | Emulation |
| --- | --- | --- |
| Checkout | One transaction: reads the cart; for each item reads the product and, if `stock >= qty`, decrements it (an item without stock is left out). If no item is left, the checkout is a skip. Otherwise it inserts the order and its lines and empties the cart. A conflict retries it from the start, up to 5 times; a sixth conflict is an abort | Composite key `order * 8 + line`; the stock decrement rewrites the whole product row (no partial update) |
| Cart update | Read-modify-write of one cart (new items), retried like checkout | — |
| Price/stock change | A Zipf-chosen product: either a new price (and band), or a restock of 10..100 units (half each), retried like checkout | Full-row update |
| Facet query | Category (Zipf), plus a brand (Zipf) in half of the queries. Counts per value of `color`, `size`, `material` and `price_band` among the matching products | No filtered facet counts or index intersection: `Txn::index_scan` on the more selective filter (decided from per-value counts known from loading), fetching only the 6 needed columns; the other filter and the counts are computed in the client |
| Global facet | Unfiltered `facet_counts` of the `color` index | — |
| Order history | A customer's (Zipf 0.8) last 20 orders | `index_lookup` on `orders.customer`, then a client-side sort by `created` (no ordered index) |
| Analytics | Revenue per category for days ≥ today − 6 (7 days) | `rizzdb_query::execute`: filter, group by `category`, `SUM(amount)` (no expressions in aggregates) |

**Throughput** counts every completed operation, including skips and aborts. Commits per second
counts committed write transactions only.

### Driver

- **Closed loop:** `--clients C` threads (default 8) run the mix, plus the analytics thread.
  There is a 10 s warm-up, then `--seconds S` (default 120) are measured.
- **Paced mode:** `--rate R` runs the mix open-loop at R operations/s in total, each client at
  R / C. An operation's latency counts from its *scheduled* start, so queueing is included (no
  coordinated omission). A backlog shows up as growing latency, not as a lower rate.
- **Facet dirty sets:** while measuring, `index_dirty_len` of each facet index is sampled once
  a second, and the maximum is reported. This is the baseline for P2 exit criterion 3 (a
  stock or price update should not dirty unrelated facets).
- **Durability:** `StdVfs` on `--dir`, default durability; a checkpoint after loading.
- **Test mode:** `--ops N` (library only). Each client cycles through the mix N times, so every
  operation runs, and analytics runs once.

### Analytics comparison

`eshop-analytics --dir D --lines N --csv F`:

1. **Load.** Generates N lines (category Zipf 1.1, `day` uniform over the 365 days before day
   20 000) and inserts them in transactions of 10 000 rows into a column-primary table,
   writing the same rows to `F`.
2. **Compact.** `checkpoint_flushing`, `lsm_compact_all`, `checkpoint`.
3. **Reopen.** Drops the engine and the OS page cache (`sync; echo 3 > drop_caches`, recorded
   whether it worked), then reopens. The open is not timed.
4. **Cold.** Times Q1, Q2 and Q3 once, in this order:
   - Q1: `SUM(amount)`;
   - Q2: `SUM(amount)` grouped by `category`;
   - Q3: `SUM(amount)` grouped by `category` where `day >= D`, with `D = 20 000 − 6` (7 days),
     a literal passed to both engines.
5. **Warm.** Best of 3 for each query.
6. **Outputs.** The cross-check values are Q1's sum, and Σ (category + 2) × sum for Q2 and for
   Q3. The command also writes `duckdb-load.sql` and `duckdb-queries.sql`.

**DuckDB side.**
- **Binary:** the DuckDB CLI release `v1.1.3` (linux-amd64), downloaded by the runner; its
  sha256 is recorded in the results.
- **Load:** the CSV into a native DuckDB database, with explicit `BIGINT` columns and a
  `CHECKPOINT`.
- **Cold run:** after dropping the page cache, one fresh CLI process runs Q1–Q3 in order with
  `.timer on`.
- **Warm run:** a second process runs each query 3 times.
- **Threads:** both runs are done twice, with `SET threads = 4` and with `SET threads = 1`.
- **Cross-check:** the runner compares DuckDB's values with RizzDB's and records `MISMATCH` if
  they differ.

RizzDB is single-threaded. **P2 exit criterion 4's factor is against DuckDB with one thread.** The
4-thread figure is reported for context.

**Scale.** The run uses 10 M lines. `scan_table_columns` materializes one batch, so 50 M lines
would measure the materialization rather than the scan. P2 measures 50 M after Phase 25
(streaming scans). Peak RSS at 10 M is recorded.

### fsync gate

`commit-disk --fio-p50-us X`, where X is fio's `jobs[0].sync.lat_ns.percentile["50.000000"]` /
1 000 for the same disk (4 KiB `write` plus `fdatasync`, `ioengine=sync`, 30 s). The run is
valid when both hold:

- **X ≥ 20 µs.** Below that, a device acknowledges before reaching stable media. *Limit:* a
  power-loss-protected enterprise NVMe can be honest and faster than 20 µs, and the gate would
  reject it.
- **The WAL's `sync_data` p50 at W = 1 is at least 0.5 X.** fio overwrites a laid-out file
  while the WAL appends, so the WAL's sync is expected to be slower, not faster. *Limit:* a
  storage stack that lies with more than 20 µs latency fools fio too. The gate catches a cache
  that acknowledges in microseconds, not every lie.

If the runner cannot parse X, `commit-disk` runs with the Phase 10 gate, and `fio-gate.txt`
says `fio unavailable`. The 16 KiB comparison stays in the report as information.

### Suites

| Suite | Commands, in order | Estimate |
| --- | --- | --- |
| `smoke` | fio both disks; `commit-disk` both disks | 15 min |
| `baseline` | fio both disks; `commit-disk --fio-p50-us` both disks (≈ 3 min each); `eshop` NVMe (load ≈ 2 min + 130 s); `eshop` pd; `eshop --rate R` NVMe, with R = 50 % of the NVMe closed-loop ops/s; `latency --seconds 60` reference and LSM (≈ 4 min with setup); `latency --seconds 600 --storage lsm` and `--storage column` (≈ 22 min); `lsm-reads --rows 1000000` (≈ 5 min); `recovery --storage lsm` and `column --rows 1000000` (≈ 6 min) | ≈ 70 min |
| `analytics` | `eshop-analytics --lines 10000000` plus DuckDB at 4 and 1 threads | ≈ 30 min |

Each command is logged with its wall time, and run 1's times recalibrate the estimate.

**Runner.**
- **`run_cmd` wrapper:** every command runs through it, outside the ERR trap. It uses
  `/usr/bin/time -v` (the `time` package is installed) and records `<name>.txt`, `<name>.time`
  and, on failure, a line in `failures.txt`. It then uploads the run directory.
- **Status:** the final `status` is `ok`, `partial` (some command failed) or `failed` (the
  setup failed). The gateway passes the status through; `bench-gcp.md` documents `partial`.
- **Dry run:** `RIZZDB_SUITE_DRY=1 bash gce-startup.sh <suite>` prints a suite's commands
  without the VM setup (the suite lists are functions).

### Targets

The rules turning the baseline into P2 exit-criterion numbers (exit 6). B stands for the
Phase 18 median, F for fio's fdatasync rate (1 / p50) on the local NVMe.

| P2 criterion | Target rule |
| --- | --- |
| 1, e-shop commits | Checkout p99 ≤ 10 ms on NVMe at 50 % of closed-loop load, and commit throughput ≥ 2 × B (closed loop, NVMe) |
| 2, group commit | `commit-disk` W = 16 ≥ 4 × W = 1, NVMe and pd; no single `commit()` > 100 ms |
| 3, facets | A filtered facet query p99 ≤ B's facet p99 / 3, with filtered counts as one engine call; the price/stock operation leaves the dirty sets of `brand`, `category`, `color`, `size` and `material` empty |
| 4, analytics | Q2 / Q3 warm ≤ 3 × DuckDB with 1 thread, at 10 M lines (50 M after Phase 25) |
| 6, write amplification | ≤ 10× WAL-only at 100 commits/s (P1: 58.4×) |

## Test plan

- **`eshop` smoke test** (`tests/eshop.rs`): 1 000 products, `--ops` mode with 4 clients,
  `SimVfs`.
  - Every operation runs, and at least one checkout commits.
  - The stock invariant holds: initial stock + committed restocks − the quantities in order
    lines written by the workload = current stock, for every product (no lost update).
- **`eshop-analytics` at 50 000 lines:** the cross-check values equal a computation over the
  CSV, and Q1 agrees after a reopen.
- **fio gate:** a unit test of `disk::gate`. It accepts the smoke run's NVMe and pd values,
  which the Phase 10 gate rejects for pd, and rejects microsecond acknowledgements and a WAL
  sync faster than half the raw device.
- **Runner:** `bash -n`, and the dry run lists each suite's commands.

## Open questions

None.

## Work items

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | fio gate | Exit 2; unit test | — | Implemented | |
| 2 | `eshop` data set, workload and driver | Exit 3; smoke test and stock invariant | — | Implemented | |
| 3 | `eshop-analytics` with CSV and DuckDB SQL | Exit 4 (RizzDB side); equality test | 2 | Implemented | |
| 4 | Runner suites `baseline` and `analytics` with DuckDB | Exit 1, 4 | 1–3 | Implemented | gateway runs `p18-*`; crosscheck parse fix |
| 5 | Three baseline runs, the analytics run, results, targets | Exit 5–7 | 4 | Implemented | [results](../experiments/phase-18-results.md), `p2-plan.md` targets |

## Implementation notes

- Bytes per commit come from `/proc/self/io` (`write_bytes`, all process writes) rather than WAL
  bytes, which have no public counter (review finding 2). The figure includes flushes,
  compactions and checkpoints, so it is the write volume the device sees per commit.

## Review log

| Item | Source | Finding | Resolution |
| --- | --- | --- | --- |
| spec | agent review | 1 Most baseline commands run on `SimVfs` | Table "Where each command runs": device-dependent commands on `StdVfs`; write amplification is a byte ratio; latency/reads are the CPU baseline |
| spec | agent review | 2 WAL bytes per commit not measurable | Bytes written per commit from `/proc/self/io` (implementation notes) |
| spec | agent review | 3 Stock invariant vs restocks; behavior at `stock < qty` | Restocks tracked per product and added; items without stock are left out, an empty checkout is a skip |
| spec | agent review | 4 Targets not checkable; how three runs combine | Section "Targets" with rules; exit 5: median, 25 % rule |
| spec | agent review | 5 Analytics share contradictory | Dedicated thread, back to back, reported separately |
| spec | agent review | 6 Facet emulation vague; `index_scan` cheaper | `index_scan` with the 6 needed columns; selectivity from load-time counts; distributions stated |
| spec | agent review | 7 Sizes and links unspecified | Customer Zipf 0.8, cart ids, cart emptying, time span, order-id counter stated |
| spec | agent review | 8 Paced rate and latency start | R = 50 % of closed-loop; latency from scheduled start |
| spec | agent review | 9 Cold not cold; no cross-check; types; Q3 days; DuckDB version; threads; compaction API | All addressed in "Analytics comparison" |
| spec | agent review | 10 Only 10 M lines | 10 M with RSS; 50 M after Phase 25, reason stated |
| spec | agent review | 11 fio field, fallback, limits | Field named, fallback recorded, both limits documented, 16 KiB comparison kept as information |
| spec | agent review | 12 Runner: ERR trap, `time` package, `partial`, Spot loss, dry run | "Runner" paragraph |
| spec | agent review | 13 Analytics once or three times | Once (exit 5) |
| spec | agent review | 14 Plan coverage: install cost, 4× reads, dirty sets | Install cost and 4× out of scope with reasons; dirty sets sampled |
| spec | agent review | 15 Time estimate | Per-command breakdown; wall time logged |
| spec | agent review | 16 Determinism, index attach, aborts in throughput | Stated in "E-shop data set" and "Operations" |
| spec | agent review | 17 Time-boxed smoke test may miss operations | `--ops` mode |
| spec | agent review | 18 Bitmap index on `orders.customer` | Named as an emulation, memory reported |

## Retro

- Running every measurement through the gateway worked: four runs, no approvals, each VM
  deleted itself; about 2.5 h per baseline run.
- The baseline is CPU-bound by emulated facet queries, so the e-shop numbers mostly measure
  the gap list; the paced run's tails show head-of-line blocking behind facets per client.
- Analytics is 50–60× DuckDB (1 thread): the largest gap in P2, decided in Phase 25.
- The crosscheck script misparsed DuckDB's table output; the check was redone by hand. Parsing
  output with grep is fragile; later suites should have the bench write machine-readable lines.
