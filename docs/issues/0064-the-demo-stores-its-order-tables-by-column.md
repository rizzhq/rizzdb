---
id: ISS-0064
title: "The demo stores its order tables by column"
status: done
closed: 2026-12-04
priority: P1
milestone: MS-0006
depends: []
created: 2026-12-04
---

# ISS-0064 — The demo stores its order tables by column

## Goal

- E2 (first request ≤ 300 ms): the analytics page is at 317 ms deployed (655143a; 258-374),
  most of it CPU: its three SQL queries scan `orders` and `order_items` row-stored, decoding
  every row (~1,200 instructions a row in the merge cursor and the row decoder; callgrind).
- When closed: the demo creates `orders` and `order_items` with `storage = 'column'`, as
  `products`: the analytics queries read only the columns they aggregate.

## Behavior

- A demo schema choice only; the engine is unchanged. Checkout writes and the orders page
  work as before (`http_api` end-to-end test).

## Tests

- The demo's tests (`seed_small_and_reopen_idempotent`, `http_api` end to end) pass on the
  column tables.

## Outcome

Delivered as specified. Cold first request, 1M image, local laptop disk with the page cache
dropped (`cold.py`), row tables → column tables: analytics 163 → 100 ms, the "EXPLAIN
ANALYZE join" preset 43 → 6 ms, top cities 44 → 37 ms, orders page 0.7 → 1.7 ms. The image is
481 MiB (was 494). Deployed (E2 medians of 3, engine ms): 655143a (row tables) against 4d3ca75 (column tables,
run 47268184745): analytics 317 → 227, the "EXPLAIN ANALYZE join" preset 32 → 14, top cities
76 → 48, orders page 0.5 → 4.4; warm (E4) analytics ~100 ms, the orders page 0.1 ms; E5 peak
RSS 298 MiB.
