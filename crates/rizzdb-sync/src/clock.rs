//! The clock seam (ADR-0017, amends ADR-0011): monotonic time for pin ages and timeouts.
//! Production uses [`SystemClock`]; deterministic tests use [`SimClock`], which moves only when
//! the test moves it. `Instant::now` is disallowed elsewhere in engine code (clippy
//! `disallowed-methods`), so nothing that decides anything bypasses this seam.

use std::sync::Arc;
use std::time::Duration;

use crate::sync::{AtomicU64, Mutex, Ordering, lock};

/// Monotonic time in nanoseconds since the clock's origin. Never decreases.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MonoTime(pub u64);

impl MonoTime {
    /// The time elapsed from `earlier` to `self`, zero if `earlier` is later.
    #[inline]
    pub fn saturating_since(self, earlier: MonoTime) -> Duration {
        Duration::from_nanos(self.0.saturating_sub(earlier.0))
    }

    /// `self + d`, saturating.
    #[inline]
    pub fn saturating_add(self, d: Duration) -> MonoTime {
        MonoTime(self.0.saturating_add(nanos(d)))
    }
}

fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// A source of monotonic time.
pub trait Clock: Send + Sync + std::fmt::Debug {
    /// Monotonic: a later call never returns less (invariant 6 relies on it for pin ages).
    fn now(&self) -> MonoTime;

    /// Registers `wake`, called after every move of a test clock (waits in real-time slices
    /// re-read the clock, and [`SimClock`] wakes them at once so they time out
    /// deterministically). The system clock never calls it; dropped hooks are forgotten.
    fn on_advance(&self, wake: std::sync::Weak<dyn Fn() + Send + Sync>) {
        let _ = wake;
    }

    /// Called outside engine locks immediately before a bounded wait of up to `max` for
    /// background or storage progress, returning the real-time slice to sleep (`max` by
    /// default). Test clocks attached to a halted simulated device advance simulated time here
    /// and return `Duration::ZERO` so post-halt `stall_timeout` waits resolve deterministically
    /// without real-time sleeps.
    fn before_wait(&self, max: Duration) -> Duration {
        max
    }
}

/// `Instant` elapsed since construction: the only engine use of `Instant::now` that decides
/// anything.
#[derive(Debug)]
pub struct SystemClock {
    origin: std::time::Instant,
}

impl SystemClock {
    /// A clock whose origin is now.
    #[allow(clippy::disallowed_methods)] // clock seam (ADR-0017): the system clock itself
    pub fn new() -> Self {
        Self {
            origin: std::time::Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    #[allow(clippy::disallowed_methods)] // clock seam (ADR-0017): the system clock itself
    fn now(&self) -> MonoTime {
        MonoTime(nanos(self.origin.elapsed()))
    }
}

/// A deterministic clock for tests: starts at 0 and moves only through [`SimClock::advance`]
/// and [`SimClock::set`], each of which then calls the registered wake hooks.
pub struct SimClock {
    now: AtomicU64,
    wakes: Mutex<Vec<std::sync::Weak<dyn Fn() + Send + Sync>>>,
}

impl Default for SimClock {
    fn default() -> Self {
        Self {
            now: AtomicU64::new(0),
            wakes: Mutex::new(Vec::new()),
        }
    }
}

impl std::fmt::Debug for SimClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimClock")
            .field("now", &self.now)
            .finish_non_exhaustive()
    }
}

impl SimClock {
    /// A clock at 0.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn update_now(&self, mut f: impl FnMut(u64) -> u64) {
        let mut cur = self.now.load(Ordering::Acquire);
        loop {
            let next = f(cur);
            match self
                .now
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Moves the clock forward by `d` (saturating at `u64::MAX` ns).
    pub fn advance(&self, d: Duration) {
        let delta = nanos(d);
        self.update_now(|cur| cur.saturating_add(delta));
        self.wake();
    }

    /// Jumps the clock forward by `d` (saturating), simulating a sudden forward jump (e.g. VM pause
    /// or NTP step) and waking all registered waiters.
    pub fn jump_forward(&self, d: Duration) {
        self.advance(d);
    }

    /// Jumps the clock backward by `d` (saturating at 0), simulating a hostile non-monotonic clock
    /// anomaly so callers can verify zero underflows, lost commits, or wedged timers/GC.
    pub fn jump_backward(&self, d: Duration) {
        let delta = nanos(d);
        self.update_now(|cur| cur.saturating_sub(delta));
        self.wake();
    }

    /// Calls every live wake hook (outside the hook list's lock).
    fn wake(&self) {
        let live: Vec<_> = {
            let mut wakes = lock(&self.wakes);
            wakes.retain(|w| w.strong_count() > 0);
            wakes.iter().filter_map(std::sync::Weak::upgrade).collect()
        };
        for wake in live {
            wake();
        }
    }

    /// Sets the clock to `t`.
    ///
    /// # Panics
    ///
    /// If `t` is below the current time (the clock is monotonic).
    pub fn set(&self, t: MonoTime) {
        let mut cur = self.now.load(Ordering::Acquire);
        loop {
            assert!(
                cur <= t.0,
                "SimClock::set({t:?}) below the current time {cur} ns"
            );
            if cur == t.0 {
                break;
            }
            match self
                .now
                .compare_exchange_weak(cur, t.0, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
        self.wake();
    }
}

impl Clock for SimClock {
    fn now(&self) -> MonoTime {
        MonoTime(self.now.load(Ordering::Acquire))
    }

    fn on_advance(&self, wake: std::sync::Weak<dyn Fn() + Send + Sync>) {
        let mut wakes = lock(&self.wakes);
        wakes.retain(|w| w.strong_count() > 0);
        wakes.push(wake);
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn sim_clock_moves_only_when_told() {
        let c = SimClock::new();
        assert_eq!(c.now(), MonoTime(0));
        c.advance(Duration::from_nanos(5));
        c.set(MonoTime(9));
        assert_eq!(c.now(), MonoTime(9));
        assert_eq!(
            c.now().saturating_since(MonoTime(4)),
            Duration::from_nanos(5)
        );
        assert_eq!(MonoTime(1).saturating_since(MonoTime(4)), Duration::ZERO);
    }

    #[test]
    fn sim_clock_calls_its_live_wake_hooks() {
        let c = SimClock::new();
        let calls = Arc::new(AtomicU64::new(0));
        let n = calls.clone();
        let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            n.fetch_add(1, Ordering::Relaxed);
        });
        c.on_advance(Arc::downgrade(&hook));
        c.advance(Duration::from_secs(1));
        c.set(MonoTime(5_000_000_000));
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        drop(hook);
        c.advance(Duration::from_secs(1));
        assert_eq!(
            calls.load(Ordering::Relaxed),
            2,
            "a dropped hook is forgotten"
        );
    }

    #[test]
    fn sim_clock_on_advance_prunes_dead_weak_hooks() {
        let c = SimClock::new();
        for _ in 0..64 {
            let ephemeral: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
            c.on_advance(Arc::downgrade(&ephemeral));
            drop(ephemeral);
        }
        let live: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        c.on_advance(Arc::downgrade(&live));
        assert_eq!(lock(&c.wakes).len(), 1);
        drop(live);
    }

    #[test]
    #[should_panic(expected = "below the current time")]
    fn sim_clock_never_goes_back() {
        let c = SimClock::new();
        c.set(MonoTime(10));
        c.set(MonoTime(3));
    }

    #[test]
    fn system_clock_is_monotonic() {
        let c = SystemClock::new();
        let a = c.now();
        assert!(c.now() >= a);
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;

    #[test]
    fn loom_sim_clock_advance_and_wake_visibility() {
        crate::sync::check_model("sim_clock_advance_and_wake_visibility", 4, || {
            let clock = SimClock::new();
            let woke = Arc::new(AtomicU64::new(0));
            let woke_c = Arc::clone(&woke);
            let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                woke_c.fetch_add(1, Ordering::Release);
            });

            let c1 = Arc::clone(&clock);
            let h1 = Arc::downgrade(&hook);
            let t1 = loom::thread::spawn(move || {
                c1.on_advance(h1);
                c1.now()
            });

            let c2 = Arc::clone(&clock);
            let t2 = loom::thread::spawn(move || {
                c2.advance(Duration::from_nanos(10));
            });

            let observed = t1.join().expect("register thread");
            t2.join().expect("advance thread");
            assert_eq!(clock.now(), MonoTime(10));
            // Either t1 registered before advance (hook fired), or t1 observed the advanced time.
            assert!(
                woke.load(Ordering::Acquire) >= 1 || observed >= MonoTime(10),
                "lost wake: observed={observed:?}, woke={}",
                woke.load(Ordering::Acquire)
            );
            drop(hook);
        });
    }
}

#[cfg(all(test, shuttle, not(loom)))]
mod shuttle_tests {
    use super::*;

    #[test]
    fn shuttle_sim_clock_concurrent_advance_and_hook_pruning() {
        crate::sync::check_pct(
            "sim_clock_concurrent_advance_and_hook_pruning",
            3,
            64,
            || {
                let clock = SimClock::new();
                let woke = Arc::new(AtomicU64::new(0));
                let woke_c = Arc::clone(&woke);
                let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                    woke_c.fetch_add(1, Ordering::Release);
                });

                let c1 = Arc::clone(&clock);
                let h1 = Arc::downgrade(&hook);
                let t1 = shuttle::thread::spawn(move || {
                    let dead: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
                    c1.on_advance(Arc::downgrade(&dead));
                    drop(dead);
                    c1.on_advance(h1);
                    c1.now()
                });

                let c2 = Arc::clone(&clock);
                let t2 = shuttle::thread::spawn(move || {
                    c2.advance(Duration::from_nanos(7));
                    c2.advance(Duration::from_nanos(5));
                });

                let observed = t1.join().expect("register thread");
                t2.join().expect("advance thread");
                assert_eq!(clock.now(), MonoTime(12));
                assert!(woke.load(Ordering::Acquire) >= 1 || observed >= MonoTime(12));
                drop(hook);
            },
        );
    }
}
