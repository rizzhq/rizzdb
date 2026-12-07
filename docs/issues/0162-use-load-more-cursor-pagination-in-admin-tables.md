---
id: ISS-0162
title: "Use Load More cursor pagination in Admin tables instead of Next/Prev"
status: done
priority: P1
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0162 — Use Load More cursor pagination in Admin tables instead of Next/Prev

## Goal

After `ISS-0161` introduced keyset cursor pagination (`?after=` / `?before=`), Admin tables rendered `First` / `Prev` / `Next` buttons that replaced the visible slice and persisted transient cursor parameters in the browser URL. Using in-place **Load more** matches the Storefront UX (`StoreView.tsx`), keeps the browser URL clean, and uses the backend `?after=<next_cursor>` keyset seeks naturally.

When this issue closes:
- `web/src/components/Pagination.tsx` renders `Showing X of Y` and a `Load N more` button (or `All Y loaded` once exhausted) instead of `First` / `Prev` / `Next`.
- `web/src/views/AdminView.tsx` appends the next batch fetched via `?after=<next_cursor>` across Products, Orders, and Customers, deduplicates by row `id`, guards against stale responses when switching tabs/filters (`reqSeqRef`), and resets cleanly on filter changes.
- `web/src/lib/url.ts` no longer persists transient `after` / `before` cursors in the browser URL.

## Outcome

- Updated `web/src/components/Pagination.tsx` to a `Load N more` cursor footer with loading disabled state and `All N loaded` completion indicator.
- Updated `web/src/views/AdminView.tsx` with `buildListUrl`, `reqSeqRef` stale-request guarding, and `handleLoadMore` appending keyset-fetched rows across Products, Orders, and Customers.
- Removed transient `after` / `before` fields from `AdminQueryState` in `web/src/lib/url.ts` while keeping the backend `?after=` / `?before=` keyset API intact.
- Verified with `npm --prefix web run check`, `node --check`, `cargo nextest run -p rizzdb-demo-shop -p rizzdb-otel`, and a live headless Playwright walkthrough + visual inspection (25 → 50 unique rows across Orders, Low-Stock Products, and Customers via `?after=` seeks, 0 console/page/HTTP errors).
