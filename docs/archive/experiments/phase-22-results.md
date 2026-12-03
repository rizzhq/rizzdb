# Phase 22 results — keys and types

- **Commits measured:**
  - pre: `978a74b` (item 0: the WAL-bytes and dirty-insert counters, before any format change);
  - post: `b290c0a5cedb8f22f4a941c421ed8fb9596ed7dc` (items 1–11, the review fixes, ADR-0028 and
    the two regression fixes of note 54).
- **Host:** GCE `c3-standard-4-lssd` Spot, us-central1-a, launched through the bench gateway,
  suite `reads` (spec, Measurement).
- **Runs:** `p22-pre-1..3` and `p22-post-5..7`; figures are medians of three. Raw outputs:
  [`raw/`](../../experiments/raw/).
  - `p22-post-1..3` at `fb3ce71`, before the regression fixes, are kept as a record. They found
    the misses that note 54 fixed (analytics Q1–Q3 at 1.16–1.28 × pre, point by key warm
    1.15 ×).
  - `p22-post-4` at `b290c0a` is lost: the guest kernel hit an ext4 oops during
    `eshop-analytics` (serial console, 2026-11-16 20:05 UTC). Its partial outputs are kept.
  - `p22-pre-4` is a control: the pre commit `978a74b` re-run on the post runs' image. See
    "Kernel change" below.
- **Kernel change:** the Debian image moved from kernel `6.1.0-54` (every pre run and
  `p22-post-1..3`) to `6.1.0-56` (`p22-post-4..7`, `p22-pre-4`). The control run shows what that
  alone moves. Every gate below is still post against the pre median, as fixed before the data.

## Gains (exits 5 and 6)

| | Pre | Post | Criterion | Met |
| --- | --- | --- | --- | --- |
| e-shop WAL bytes per commit | 587 | **200** (0.34 ×) | ≤ 0.5 × pre | yes |
| facet dirty inserts, brand / category / color / size / material | 3 887 each | **0** in each post run | 0 in every post run | yes |
| facet dirty inserts, price_band | 3 887 | 469 (421, 469, 502) | reported | |
| stock decrement mutation | `Put` ≈ 515 B | 36 B (golden test) | ≤ 40 B | yes |

The WAL ratio matches the spec's per-operation estimate (≈ 0.35 ×). Facet indexes no longer
take a dirty row for a price or stock change that does not name their column; only price
changes enter price_band.

## No regression (exit 8)

`eshop --dir /mnt/nvme/eshop`, closed loop, 120 s:

| | Pre | Post | Criterion | Met | Control `p22-pre-4` |
| --- | --- | --- | --- | --- | --- |
| ops/s | 368 | 362 (0.98 ×) | ≥ 0.95 × pre | yes | 350 |
| checkout p50 / p99 | 1.70 / 19.1 ms | 1.34 / 18.1 ms | p50 ≤ 1.1 × | yes (0.79 ×) | 1.96 ms |
| cart p50 | 1.13 ms | 0.99 ms | p50 ≤ 1.1 × | yes (0.88 ×) | 1.21 ms |
| price_stock p50 | 1.19 ms | 1.00 ms | p50 ≤ 1.1 × | yes (0.84 ×) | 1.35 ms |
| facet p50 / p99 | 15.3 / 275 ms | 16.4 / 287 ms | p50 ≤ 1.1 × | yes (1.07 ×) | 16.2 ms |
| facet_global p50 / p99 | 14.8 / 48.6 ms | **0.026 / 1.07 ms** | p50 ≤ 1.1 × | yes | 14.8 ms |
| history p50 | 127 µs | 149 µs | p50 ≤ 1.1 × | **no** (1.18 ×) | 142 µs |
| analytics p50 | 289 ms | 257 ms | p50 ≤ 1.1 × | yes (0.89 ×) | 288 ms |

| | Pre | Post | Criterion | Met | Control |
| --- | --- | --- | --- | --- | --- |
| `latency --storage lsm`, commit p50 | 37.3 µs | 41.2 µs | ≤ 1.1 × pre | **no** (1.106 ×) | 41.2 µs |
| `lsm-reads` point by key, cold p50 | 10.24 µs | 11.18 µs | ≤ 1.05 × pre | **no** (1.09 ×) | 10.65 µs |
| `lsm-reads` point by key, warm p50 | 3.44 µs | 4.21 µs | ≤ 1.05 × pre | **no** (1.22 ×) | 3.69 µs |
| `lsm-reads` key range of 100, blocks per op | 4.33 | 4.33 | ≤ pre + 0.5 | yes | 4.33 |
| `eshop-analytics` warm Q1 / Q2 / Q3 | 1.24 / 1.89 / 1.94 s | 1.14 / 1.64 / 1.60 s | ≤ 1.05 × pre | yes (0.92 / 0.86 / 0.82 ×) | 1.25 / 1.91 / 1.94 s |
| `eshop-analytics` checksums | | equal to pre in every run | equal | yes | equal |

Reported, not gated: point by RowId cold / warm 7.78 / 1.59 µs pre, 8.21 / 1.84 µs post
(control 7.89 / 1.63 µs); key range of 100 warm 106 → 112 µs (control 109 µs).

- **Writes got cheaper.** Checkout, cart and price_stock p50 fell 12–21 %: patches log a few
  slots instead of the row, and the five unrelated facet indexes stay clean. `facet_global`
  counts one bitmap whose dirty set no longer fills with unrelated product writes, so it fell
  from 15 ms to 26 µs.
- **Analytics is faster than pre** after note 54's fix: integer-backed column slots (decimals,
  dates) decode straight into the integer column, and their range check reads the frame's
  minimum and maximum.
- **Four rows miss.** The control run separates the kernel from the code:
  - **Commit p50 (1.106 ×) and history p50 (1.18 ×) are the image.** The pre code on the new
    kernel gives the same commit p50 (41.2 µs) and 1.12 × history; post against the control is
    1.00 × and 1.05 ×.
  - **Point by key is partly the code.** Against the control, post is 1.05 × cold and 1.14 ×
    warm; point by RowId, whose path Phase 22 changed only by the 8-byte row id and the
    `Key`-based tree, is 1.12 × warm against the control. A warm point read now builds and
    compares an encoded `Key` (one allocation after note 54) where it compared an `Int64`
    before. Decision 16 recorded an inline short-key representation as the remedy if this
    gate missed; it is carried to Phase 23, whose item 6 changes the same lookup path and
    re-measures it.
  - The control is one run, not three; its figures orient, they do not replace the gate.
- Every miss is recorded as a miss (decision log row 16); none is a correctness or a durability
  issue.

## Cost

Eleven gateway runs (`p22-pre-1..4`, `p22-post-1..7`, one of them lost), about $4.5 (the spec
estimated $2.5 for six).


**Correction (2026-11-18):** this figure was an estimate at about $1 an hour of machine time, never checked against billing. The billing console of `jsedlacek-nexdb-bench` shows Compute Engine at 45.4 Kč (about $2) for all P2 gateway runs through 2026-11-17, about 35 runs, so a run costs about 1.3 Kč (about $0.06) and this phase's runs cost roughly a seventh of the figure above (decision log row 25).
