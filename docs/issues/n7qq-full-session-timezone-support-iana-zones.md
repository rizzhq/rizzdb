---
id: ISS-n7qq
title: "Full session TimeZone support (IANA zones, timestamptz I/O, date_trunc, extract, AT TIME ZONE)"
status: planned
priority: P2
depends: []
created: 2026-12-22
---

# ISS-n7qq — Full session TimeZone support (IANA zones, timestamptz I/O, date_trunc, extract, AT TIME ZONE)

## Goal

Follow-up from finding 14 of the [2026-12-21 review](../reviews/2026-12-21-claude.md). In `MS-0042`
(`ISS-3h51`), non-UTC `SET timezone` is honestly rejected with SQLSTATE `0A000` (UTC-only) so
clients and ORMs never receive silently shifted timestamps.

When this issue is implemented:
- Propagate session `TimeZone` (IANA zone names and fixed offsets, including `SET timezone`,
  `RESET timezone`, `SHOW timezone`, `current_setting('timezone')`, `ParameterStatus TimeZone`,
  and startup `options=-c timezone=...`) through `QueryCtx` / `EvalEnv`.
- Apply session timezone to zone-less `timestamptz` input parsing, text output formatting,
  `timestamptz::date`, `timestamptz::timestamp`, `timestamp::timestamptz`, `extract(...)`,
  `date_trunc(...)`, and `AT TIME ZONE`.
- Verify full parity against live PostgreSQL 19 across DST transitions (e.g. `Europe/Prague`,
  `America/New_York`, `UTC`, fixed offsets).
