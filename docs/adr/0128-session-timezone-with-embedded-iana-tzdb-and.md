# ADR-0128 — Session TimeZone with embedded IANA TZDB and TZif/POSIX parser

- **Status:** accepted
- **Created:** 2026-12-30
- **Amends:** [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md), [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md), [ADR-0062](0062-unified-sql-binder-slotid-ir-and-typecoercion.md), [ADR-0080](0080-explicit-query-context-one-memory-reservation.md), [ADR-0096](0096-native-uuid-and-timestamptz-copy-to-stdout.md), [ADR-0098](0098-native-uuid-values-3-tier-sql-coercion-and.md), [ADR-0109](0109-transactional-guc-stack-unified-constraints-and.md), [ADR-0127](0127-native-interval-and-time-types.md)
- **Related:** [ADR-0011](0011-deterministic-io-and-simulation.md), [ADR-0117](0117-two-tier-no-std-crate-boundary-for-wire-kernels.md), [ADR-0119](0119-automated-trait-conformance-registry-wrapper.md)

## Context

Previously RizzDB operated strictly in UTC and rejected non-UTC `SET timezone` with SQLSTATE
`0A000`. Real PostgreSQL applications, ORMs, and analytics queries routinely set session
`TimeZone` to IANA zones (`Europe/Prague`, `America/New_York`) or fixed offsets, rely on
`AT TIME ZONE`, and expect DST-aware wall-clock calendar arithmetic (`timestamptz + INTERVAL '1 day'`)
and `date_trunc` / `extract` behavior. At the same time, `rizzdb-core` is `#![no_std]`, forbids
`unsafe` outside two audited modules, forbids thread-locals ([ADR-0080](0080-explicit-query-context-one-memory-reservation.md)), and keeps minimal
runtime dependencies with zero proc-macros ([ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md)).

## Decision

1. **Embedded TZDB + in-house TZif/POSIX parser (`rizzdb-core`):**
   - Depend only on `jiff-tzdb` (`1.0`, `#![no_std]`, zero transitive deps, zero proc-macros) as
     a static `&'static [u8]` TZif table, and implement a self-contained pure-Rust (`#![no_std]`,
     zero `unsafe`) RFC 8536 TZif v2/v3 + POSIX TZ string parser in `rizzdb-core`.
   - `TimeZone` stores `Utc`, `Fixed(i32)` (seconds east of UTC), or `Arc<TzifZone>` (pre-parsed
     64-bit transition table + local time types + parsed POSIX footer rule), giving $O(1)$ clones
     and $O(\log T)$ allocation-free offset lookups.
   - Sign and DST rules match PostgreSQL 19:
     - String timezone specs (`SET TIME ZONE 'str'`, `AT TIME ZONE 'str'`, 3-arg `date_trunc`)
       resolve IANA zones (case-insensitive), common PostgreSQL abbreviations, and POSIX TZ
       strings (where `+` is west of UTC and `-` is east of UTC, including bare `'+05:30'`).
     - Numeric and `INTERVAL` arguments to `SET TIME ZONE` (`SET TIME ZONE -5`,
       `SET TIME ZONE INTERVAL '+05:30'`) use ISO sign (`+` = east of UTC) and display as POSIX
       `<-05>+05` / `<+05:30>-05:30` in `SHOW TimeZone`.
     - Explicit offsets inside `TIMESTAMPTZ` text literals use ISO sign (`+` = east of UTC).
     - Ambiguous fall-back wall times resolve to standard time (later UTC instant); spring-forward
       gap wall times shift forward by the DST jump.
2. **Explicit propagation via `Resources` ([ADR-0080](0080-explicit-query-context-one-memory-reservation.md)):**
   - `Resources::time_zone(&self) -> &TimeZone` carries the session timezone (default `&TimeZone::UTC`,
     forwarded by every `Resources` wrapper and sourced from `SessionGucs` on `QueryCtx`).
   - All zone-sensitive operations (`TIMESTAMPTZ` text I/O over `pgwire` and `COPY`, casts
     between `TIMESTAMPTZ` and `TIMESTAMP`/`DATE`/`TEXT`, `EXTRACT`, 2-arg and 3-arg `DATE_TRUNC`,
     `AT TIME ZONE`, and `timestamptz ± interval` calendar arithmetic) take `&TimeZone` explicitly.
   - Untyped string literals compared against `TIMESTAMPTZ` are wrapped in runtime `Cast` nodes
     rather than parsed in UTC at bind time so prepared statements honor the executing session's
     `TimeZone`.
3. **Cast pushdown soundness ([ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md), [ADR-0098](0098-native-uuid-values-3-tier-sql-coercion-and.md)):**
   - `DataType::is_lossless_order_preserving_cast` returns `false` for `Date -> Timestamptz`,
     `Timestamp -> Timestamptz`, and `Timestamptz -> Timestamp`, because DST folds and
     session-dependent midnight make those conversions neither injective nor session-invariant.

## Alternatives considered

- **Full `jiff` or `chrono-tz` runtime dependency:** Pulls substantial datetime/formatting code
  or proc-macro build scripts (`chrono-tz-build` / `phf`) violating [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md).
- **Reading host `/usr/share/zoneinfo`:** Breaks `SimVfs` determinism, `#![no_std]`, and
  `FROM scratch` static containers.

## Consequences

- Full PostgreSQL 19 IANA timezone parity works identically in embedded, `SimVfs`, `#![no_std]`,
  and static container builds with zero proc-macros and zero host filesystem dependencies.
- `jiff-tzdb` adds ~300 KiB of static TZif data to the binary and should be bumped periodically
  with IANA tzdata releases.
