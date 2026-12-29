//! Centralized wall-clock and sleep boundary for `rizzdb-server` (`ADR-0011`).
//!
//! Keeps all `std::time::{Instant, SystemTime}` and `std::thread::sleep` calls in one audited
//! module so pgwire framing, transport, COPY, and protocol handlers stay free of function-wide
//! `#[allow(clippy::disallowed_methods)]` attributes.

use std::time::{Duration, Instant, SystemTime};

/// Current monotonic wall-clock instant.
#[inline]
#[allow(clippy::disallowed_methods)] // centralized server wall-clock gate (ADR-0011)
pub(crate) fn now() -> Instant {
    Instant::now()
}

/// Monotonic deadline `dur` from [`now()`].
#[inline]
pub(crate) fn deadline(dur: Duration) -> Instant {
    now() + dur
}

/// Optional monotonic deadline from an optional timeout duration.
#[inline]
pub(crate) fn opt_deadline(dur: Option<Duration>) -> Option<Instant> {
    dur.map(deadline)
}

/// Duration elapsed since `since` (saturating at zero).
#[inline]
pub(crate) fn elapsed(since: Instant) -> Duration {
    now().saturating_duration_since(since)
}

/// Current wall-clock `SystemTime` (used for Prometheus startup timestamp).
#[inline]
#[allow(clippy::disallowed_methods)] // centralized server wall-clock gate (ADR-0011)
pub(crate) fn system_now() -> SystemTime {
    SystemTime::now()
}

/// Sleeps the current server OS thread for `dur`.
#[inline]
#[allow(clippy::disallowed_methods)] // centralized server sleep gate (ADR-0011)
pub(crate) fn sleep(dur: Duration) {
    std::thread::sleep(dur);
}
