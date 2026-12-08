---
id: ISS-0181
title: "Link customer/user actors in Order Audit Timeline"
status: done
priority: P2
depends: []
created: 2026-12-08
closed: 2026-12-08
---

# ISS-0181 — Link customer/user actors in Order Audit Timeline

## Goal

In Admin Order Detail (`OrderDetailModal.tsx`), the Order Audit Timeline rendered user/customer actors such as `customer:18815` as plain text (`by Customer:18815`) without a link to the customer's 360° profile. Parse `<role>:<id>` actors (`customer`, `user`, `staff`, `admin`) and link them to Customer 360° when in Admin (displaying the customer's name when it matches the order's customer).

## Outcome

- Updated `web/src/components/OrderDetailModal.tsx` to parse `customer:<id>`, `user:<id>`, `staff:<id>`, and `admin:<id>` actors in Order Audit Timeline, displaying the order customer's name (or `Role #<id>`) as a clickable link invoking `onOpenCustomer(actorId)` in Admin.
- Rebuilt frontend assets via `(cd web && npm run check)` into `crates/rizzdb-demo-shop/assets/` and `crates/rizzdb-otel/assets/`.
- Verified via headless Playwright + Chrome on a freshly placed order (`actor = "customer:42"`), visually inspecting the Order Audit Timeline screenshot and clicking the link to open Customer 360° with zero console/page errors.

