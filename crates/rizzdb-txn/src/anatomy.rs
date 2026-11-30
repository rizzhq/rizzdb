//! Commit-section anatomy (Phase 13b item 2a, measurement only): for every hold of the commit
//! mutex, the durations of its pipeline phases, and per measurement window the longest hold with
//! its phases and each phase's own maximum.
//!
//! Recorded only when lock statistics are on (`EngineConfig::lock_stats`; never under loom): a
//! section then reads the clock once when it is entered, once per phase mark and once before it
//! is released. With lock statistics off the guard carries no anatomy and a mark is one branch
//! on `None` (measured: Phase 13 results, "Anatomy overhead").

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// What held the commit section.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SectionKind {
    /// A transaction's commit (`Txn::commit`).
    Commit,
    /// A DDL commit.
    Ddl,
    /// A maintenance install (handover attach, swap, run-merge and prune installs, LSM freezes
    /// and memtable run-merge installs).
    Maintenance,
    /// A checkpoint's capture (step 2).
    Checkpoint,
    /// Anything else (captures of representation builds, statistics reads, tests).
    #[default]
    Other,
    /// Phase 26 (ADR 0040): a backup's WAL seal (`EngineInner::backup`, step 3), so a run can
    /// read the seal's hold of the section apart from the installs.
    Seal,
}

impl SectionKind {
    /// Every kind, in index order.
    pub const ALL: [SectionKind; 6] = [
        SectionKind::Commit,
        SectionKind::Ddl,
        SectionKind::Maintenance,
        SectionKind::Checkpoint,
        SectionKind::Other,
        SectionKind::Seal,
    ];
}

/// A phase of the commit pipeline inside the commit section (Phase 10 spec, "Commit
/// pipeline"; Phase 11 order).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CommitPhase {
    /// `validate_and_assign`: recent-change table prune, liveness, validation, record built.
    Validate,
    /// The WAL write without its sync: meta validation, encoding, framing, a rollover if one
    /// happens, the append.
    WalAppend,
    /// The WAL `sync_data`.
    WalSync,
    /// Recording the commit's rows and keys in the recent-change table.
    Record,
    /// The table applies of the publish step.
    Authority,
    /// The synchronous representations' apply.
    SyncApply,
    /// The commit-stream push.
    Subscription,
    /// Publishing `visible_ts`, and everything up to the release of the mutex not marked
    /// otherwise, once the WAL write was marked (a commit that fails before it leaves its rest
    /// unmarked).
    Publication,
    /// Phase 20: the rest of the sequence step after the recent-change table (sync point,
    /// watermarks, publish queue).
    Sequence,
    /// Phase 20: a durability leader's `sync_data`, outside the section (recorded by itself,
    /// not as part of a hold: only its maximum, in [`AnatomyWindow::phase_max`]).
    DurableWait,
    /// Phase 20: a publish step's rest after the commit stream (queue pops, `visible_ts`), per
    /// hold that published.
    Publish,
}

/// Number of [`CommitPhase`]s.
pub const PHASES: usize = 11;

impl CommitPhase {
    /// Every phase, in pipeline order.
    pub const ALL: [CommitPhase; PHASES] = [
        CommitPhase::Validate,
        CommitPhase::WalAppend,
        CommitPhase::WalSync,
        CommitPhase::Record,
        CommitPhase::Authority,
        CommitPhase::SyncApply,
        CommitPhase::Subscription,
        CommitPhase::Publication,
        CommitPhase::Sequence,
        CommitPhase::DurableWait,
        CommitPhase::Publish,
    ];
}

/// One hold of the commit section, taken apart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SectionAnatomy {
    /// What held the section.
    pub kind: SectionKind,
    /// From the acquisition to just before the release.
    pub total: Duration,
    /// Per [`CommitPhase`] (index order of [`CommitPhase::ALL`]); zero for phases the hold did
    /// not mark (every phase of a non-commit hold).
    pub phases: [Duration; PHASES],
    /// Whether the WAL write rolled over to a new segment.
    pub rollover: bool,
}

impl SectionAnatomy {
    /// The part of `total` no phase accounts for (unmarked work, and the clock reads).
    pub fn unmarked(&self) -> Duration {
        self.total
            .saturating_sub(self.phases.iter().copied().sum::<Duration>())
    }
}

/// The anatomy of one measurement window ([`crate::EngineInner::take_anatomy_window`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AnatomyWindow {
    /// The window's longest hold.
    pub longest: Option<SectionAnatomy>,
    /// Per [`CommitPhase`], the longest that phase took in any hold of the window.
    pub phase_max: [Duration; PHASES],
    /// Per [`SectionKind`] (index order of [`SectionKind::ALL`]), the longest hold of the kind.
    pub kind_max: [Duration; 6],
    /// Holds recorded in the window.
    pub holds: u64,
}

fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// The engine's anatomy counters: the current window, filled by every recorded hold.
#[derive(Debug, Default)]
pub(crate) struct AnatomyStats {
    /// The current window's longest hold in ns: a hold below it takes no mutex.
    longest_ns: AtomicU64,
    phase_max_ns: [AtomicU64; PHASES],
    kind_max_ns: [AtomicU64; 6],
    holds: AtomicU64,
    longest: Mutex<Option<SectionAnatomy>>,
}

impl AnatomyStats {
    /// Records a finished hold; called after the commit mutex was released (code review of
    /// Phase 13b items 2a, 2b and 8, L1: the atomics and the window mutex are not part of the
    /// hold).
    pub(crate) fn record(&self, a: &SectionAnatomy) {
        self.holds.fetch_add(1, Relaxed);
        for (max, d) in self.phase_max_ns.iter().zip(a.phases) {
            max.fetch_max(nanos(d), Relaxed);
        }
        self.kind_max_ns[a.kind as usize].fetch_max(nanos(a.total), Relaxed);
        let total = nanos(a.total);
        if total > self.longest_ns.load(Relaxed) {
            let mut longest = self
                .longest
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if longest.is_none_or(|l| l.total < a.total) {
                *longest = Some(*a);
                self.longest_ns.fetch_max(total, Relaxed);
            }
        }
    }

    /// Records a durability leader's sync, which is not part of any hold (Phase 20): only the
    /// window's [`CommitPhase::DurableWait`] maximum.
    pub(crate) fn record_durable_wait(&self, d: Duration) {
        self.phase_max_ns[CommitPhase::DurableWait as usize].fetch_max(nanos(d), Relaxed);
    }

    /// Returns the current window and starts a new one (concurrent holds land in either).
    pub(crate) fn take_window(&self) -> AnatomyWindow {
        let mut longest = self
            .longest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let window = AnatomyWindow {
            longest: longest.take(),
            phase_max: std::array::from_fn(|i| {
                Duration::from_nanos(self.phase_max_ns[i].swap(0, Relaxed))
            }),
            kind_max: std::array::from_fn(|i| {
                Duration::from_nanos(self.kind_max_ns[i].swap(0, Relaxed))
            }),
            holds: self.holds.swap(0, Relaxed),
        };
        self.longest_ns.store(0, Relaxed);
        window
    }
}

/// The anatomy of the hold in progress, carried by the commit guard while lock statistics are
/// on.
#[derive(Debug)]
pub(crate) struct Recorder {
    started: Instant,
    last: Instant,
    anatomy: SectionAnatomy,
    /// The WAL write was marked: only then is the rest of a commit's hold its publication
    /// (a commit that failed before it leaves the rest unmarked; L2).
    wal_marked: bool,
}

impl Recorder {
    /// Starts at the acquisition (the caller has just taken the mutex).
    #[allow(clippy::disallowed_methods)] // Phase 10 spec, "Clock seam": measurement only
    pub(crate) fn start() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            last: now,
            anatomy: SectionAnatomy::default(),
            wal_marked: false,
        }
    }

    pub(crate) fn set_kind(&mut self, kind: SectionKind) {
        self.anatomy.kind = kind;
    }

    /// Attributes the time since the previous mark (or the start) to `phase`.
    #[allow(clippy::disallowed_methods)] // measurement only
    pub(crate) fn mark(&mut self, phase: CommitPhase) {
        let now = Instant::now();
        self.anatomy.phases[phase as usize] += now - self.last;
        self.last = now;
    }

    /// Splits the time since the previous mark into the WAL append and its sync (the WAL's
    /// own measurement of the sync), and records the rollover.
    #[allow(clippy::disallowed_methods)] // measurement only
    pub(crate) fn mark_wal(&mut self, last: rizzdb_log::wal::LastWrite) {
        let now = Instant::now();
        let write = now - self.last;
        let sync = last.sync.min(write);
        self.anatomy.phases[CommitPhase::WalSync as usize] += sync;
        self.anatomy.phases[CommitPhase::WalAppend as usize] += write - sync;
        self.anatomy.rollover |= last.rollover;
        self.last = now;
        self.wal_marked = true;
    }

    /// Ends the hold just before the release: the rest goes to [`CommitPhase::Publication`]
    /// for a commit whose WAL write was marked (else it stays unmarked). The caller records
    /// the result ([`AnatomyStats::record`]) after the release.
    #[allow(clippy::disallowed_methods)] // measurement only
    pub(crate) fn finish(mut self) -> SectionAnatomy {
        let now = Instant::now();
        if self.anatomy.kind == SectionKind::Commit && self.wal_marked {
            self.anatomy.phases[CommitPhase::Publication as usize] += now - self.last;
        }
        self.anatomy.total = now - self.started;
        self.anatomy
    }
}

/// Where one `commit()` call spent its time (Phase 20 item 4, measurement only; recorded with
/// lock statistics on).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CommitBreakdown {
    /// The whole call.
    pub total: Duration,
    /// `prepare`: liveness, the LSM write admission (a stall and its help steps included).
    pub prepare: Duration,
    /// Waiting for the commit section for the sequence step (the priority gate included).
    pub section_wait: Duration,
    /// The sequence step's hold.
    pub sequence: Duration,
    /// After the sequence step: the durability step (leading or following a sync) and the
    /// publish steps, until visible.
    pub visible_wait: Duration,
    /// Of `visible_wait`: the publish steps (their wait for the section included).
    pub publish: Duration,
    /// Of `visible_wait`: this commit's own syncs as the durability leader.
    pub own_sync: Duration,
}

/// The slowest commits of a measurement window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlowCommits {
    /// The slowest commit's breakdown.
    pub slowest: Option<CommitBreakdown>,
    /// Commits of 100 ms or more.
    pub over_100ms: u64,
    /// Of those, how many spent most of their time in each part: prepare, section wait,
    /// sequence, visible wait.
    pub dominated_by: [u64; 4],
}

/// The engine's [`SlowCommits`] window.
#[derive(Debug, Default)]
pub(crate) struct CommitTimes {
    slowest_ns: AtomicU64,
    window: Mutex<SlowCommits>,
}

impl CommitTimes {
    /// Records one commit.
    pub(crate) fn record(&self, b: &CommitBreakdown) {
        let total = nanos(b.total);
        let slow = b.total >= Duration::from_millis(100);
        if total <= self.slowest_ns.load(Relaxed) && !slow {
            return;
        }
        let mut w = self
            .window
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if w.slowest.is_none_or(|s| s.total < b.total) {
            w.slowest = Some(*b);
            self.slowest_ns.fetch_max(total, Relaxed);
        }
        if slow {
            w.over_100ms += 1;
            let parts = [b.prepare, b.section_wait, b.sequence, b.visible_wait];
            let max = parts.iter().copied().max().unwrap_or_default();
            if let Some(i) = parts.iter().position(|p| *p == max) {
                w.dominated_by[i] += 1;
            }
        }
    }

    /// Returns the window and starts a new one.
    pub(crate) fn take(&self) -> SlowCommits {
        let mut w = self
            .window
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.slowest_ns.store(0, Relaxed);
        std::mem::take(&mut *w)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hold(kind: SectionKind, total_us: u64, phase: CommitPhase) -> SectionAnatomy {
        let mut phases = [Duration::ZERO; PHASES];
        phases[phase as usize] = Duration::from_micros(total_us);
        SectionAnatomy {
            kind,
            total: Duration::from_micros(total_us),
            phases,
            rollover: false,
        }
    }

    #[test]
    fn a_window_keeps_its_longest_hold_and_phase_maxima_then_resets() {
        let s = AnatomyStats::default();
        s.record(&hold(SectionKind::Commit, 10, CommitPhase::WalSync));
        s.record(&hold(SectionKind::Checkpoint, 30, CommitPhase::Validate));
        s.record(&hold(SectionKind::Commit, 20, CommitPhase::WalAppend));
        let w = s.take_window();
        assert_eq!(w.holds, 3);
        assert_eq!(w.longest.unwrap().kind, SectionKind::Checkpoint);
        assert_eq!(w.longest.unwrap().total, Duration::from_micros(30));
        assert_eq!(
            w.phase_max[CommitPhase::WalAppend as usize],
            Duration::from_micros(20)
        );
        assert_eq!(
            w.kind_max[SectionKind::Commit as usize],
            Duration::from_micros(20)
        );
        let empty = s.take_window();
        assert_eq!(empty, AnatomyWindow::default());
        s.record(&hold(SectionKind::Commit, 5, CommitPhase::Authority));
        assert_eq!(
            s.take_window().longest.unwrap().total,
            Duration::from_micros(5)
        );
    }

    #[test]
    fn a_recorder_splits_the_wal_write_and_attributes_the_rest_to_publication() {
        let s = AnatomyStats::default();
        let mut r = Recorder::start();
        r.set_kind(SectionKind::Commit);
        r.mark(CommitPhase::Validate);
        std::thread::sleep(Duration::from_millis(2));
        r.mark_wal(rizzdb_log::wal::LastWrite {
            sync: Duration::from_millis(1),
            rollover: true,
        });
        s.record(&r.finish());
        let a = s.take_window().longest.unwrap();
        assert!(a.rollover);
        assert_eq!(
            a.phases[CommitPhase::WalSync as usize],
            Duration::from_millis(1)
        );
        assert!(a.phases[CommitPhase::WalAppend as usize] >= Duration::from_millis(1));
        assert!(a.total >= Duration::from_millis(2));
        assert!(a.unmarked() < Duration::from_millis(1));
    }
}
