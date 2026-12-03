---
id: ISS-0024
title: "Demo E-shop (seed data, HTTP API, UI & Cloud Run deploy)"
status: done
depends: [ISS-0005, ISS-0007, ISS-0008]
---

# ISS-0024 — Demo E-shop (seed data, HTTP API, UI & Cloud Run deploy)

## Outcome

Self-contained Demo E-shop (`crates/rizzdb-demo-shop`) over embedded `rizzdb` + `rizzdb-events`
with deterministic seeder (`10k` products, `40k` orders, `100k` items, `86.5k` events; `16 MiB`
on disk), faceted storefront, ACID checkout, SQL OLAP + roaring funnel/cohort dashboard,
read-only SQL playground, live SQL/Latency Inspector, and pre-seeded scale-to-zero Cloud Run
`Dockerfile` + [deploy-demo-shop.md](../deploy-demo-shop.md).

## Specs

Phases [52](../archive/phases/phase-52-demo-eshop.md)
