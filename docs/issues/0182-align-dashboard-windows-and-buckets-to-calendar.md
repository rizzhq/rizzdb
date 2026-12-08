---
id: ISS-0182
title: "Align dashboard windows and buckets to calendar midnight and clock hours"
status: done
priority: P2
depends: []
created: 2026-12-08
closed: 2026-12-08
---

# ISS-0182 — Align dashboard windows and buckets to calendar midnight and clock hours

## Goal

Dashboard `7d` and `30d` windows (and their daily chart bars) rolled backward from the exact current second (e.g., `Dec 1, 09:42 – Dec 8, 09:42`), splitting calendar days awkwardly across bars and showing noisy minute timestamps in drill-down chips. Align `7d`/`30d` windows and daily buckets to local calendar midnight (`00:00`) and `24h` windows/buckets to clock hours (`:00`), format whole-day drill-down ranges cleanly (`Dec 2 – Dec 8` / `Dec 4`), and preserve 100% Dashboard-to-detail parity (including live 5-minute `online_users`).

## Outcome

- Updated `admin_dashboard` in `crates/rizzdb-demo-shop/src/admin.rs` and `GET /api/dashboard` in `crates/rizzdb-demo-shop/src/http.rs` to accept `tz_offset_min` (JS `getTimezoneOffset()` convention, clamped to `-840..=840`, default `0`), align `7d`/`30d` to local calendar midnight (`00:00` through end of today) and `24h` to full clock hours (`:00` through end of the current hour), and expose `online_end_ms` separately so the live 5-minute `online_users` drill-down stays exact.
- Updated `web/src/views/AdminView.tsx` to pass `tz_offset_min`, use `online_end_ms` for online drill-downs, and format drill-down `Period:` chips via `fmtPeriodRange` (whole calendar days render as `Dec 2 – Dec 8` or `Dec 4`; hourly ranges render cleanly with `:00` clock hours).
- Rebuilt frontend assets via `(cd web && npm run check)`, updated `admin_dashboard_parity_full_editing_and_category_facets` in `crates/rizzdb-demo-shop/tests/admin_lifecycle.rs` to verify CET midnight/hour boundary alignment and full parity (14/14 pass), and verified via headless Playwright + Chrome in `Europe/Prague` timezone with visual screenshot inspection and zero console/page errors.

