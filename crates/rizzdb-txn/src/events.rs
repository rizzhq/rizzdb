//! Background events (ADR-0042 decision 5): the engine reports what its background tasks did
//! wrong, and what a `Drop` without `Engine::close` found, through
//! [`EngineConfig::events`](crate::EngineConfig::events) instead of a logging dependency. The
//! default sink writes one line per event to stderr; an embedder maps events to its logger.
//! Events are sent with no engine lock held (a task step may hold the close gate's shared
//! side).

use rizzdb_core::Error;

use crate::clock::MonoTime;
use crate::{EngineInner, TaskName};

/// Receives the engine's events (any thread; no engine lock is held during the call, but a
/// task step may be in progress: a sink must not close the engine).
pub trait EventSink: Send + Sync {
    /// One event.
    fn event(&self, event: &Event);
}

/// What the engine reports.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    /// A step of background task `task` failed with `error`, its `failures`-th consecutive
    /// failure; [`Engine::background_errors`](crate::EngineInner::background_errors) holds it
    /// until a step of the same task succeeds.
    TaskFailed {
        /// The failing task.
        task: TaskName,
        /// The step's error.
        error: Error,
        /// Consecutive failed steps, this one included.
        failures: u32,
    },
    /// A step of `task` succeeded after `failures` failed ones; its error is cleared.
    TaskRecovered {
        /// The task.
        task: TaskName,
        /// The failed steps before this success.
        failures: u32,
    },
    /// The engine was closed by dropping it without `Engine::close`: `error` is what `close`
    /// would have returned.
    Closed {
        /// The close's first error, if any.
        error: Option<Error>,
    },
    /// Background scrubbing detected latent on-disk corruption in `file`.
    ScrubCorruption {
        /// Affected file or structure name.
        file: String,
        /// Diagnostic description of the checksum or structural failure.
        detail: String,
    },
}

impl Event {
    /// The event as one line, or `None` for one that reports nothing wrong (a `Closed` without
    /// an error).
    pub fn line(&self) -> Option<String> {
        match self {
            Event::TaskFailed {
                task,
                error,
                failures,
            } => Some(format!(
                "background task {task} failed ({failures} in a row): {error}"
            )),
            Event::TaskRecovered { task, failures } => Some(format!(
                "background task {task} recovered after {failures} failures"
            )),
            Event::Closed { error: Some(e) } => Some(format!("closed by drop: {e}")),
            Event::Closed { error: None } => None,
            Event::ScrubCorruption { file, detail } => Some(format!(
                "background scrub detected corruption in {file}: {detail}"
            )),
        }
    }
}

/// A background task's unresolved failure (ADR-0042 decision 4): recorded by the failing
/// step before it returns, cleared by a later successful step of the same task (I3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackgroundError {
    /// The failing task.
    pub task: TaskName,
    /// Its last step's error (a storage step that met several trees' errors: the first).
    pub error: Error,
    /// Failed steps since the last success (a storage step's further trees' errors each
    /// count too).
    pub failures: u32,
    /// When the first of them was recorded (the engine's clock).
    pub since: MonoTime,
}

/// The engine's unresolved background failures, by task (a leaf lock: no engine lock is
/// taken under it, and events are sent after it is released).
pub(crate) type BackgroundErrors = rizzdb_sync::sync::Mutex<ErrorMap>;

/// The recorded failures, each with the number of the record that last changed it (review
/// of 30b, D1: a success clears only the record it checked).
#[derive(Default)]
pub(crate) struct ErrorMap {
    by_task: std::collections::BTreeMap<TaskName, (BackgroundError, u64)>,
    retry_at: std::collections::BTreeMap<TaskName, MonoTime>,
    next_seq: u64,
}

impl ErrorMap {
    /// The first recorded failure's error, if any.
    pub(crate) fn first_error(&self) -> Option<Error> {
        self.by_task.values().next().map(|(b, _)| b.error.clone())
    }

    /// Records a failed step of `task`; returns the record's number and the event.
    fn note_failure(
        &mut self,
        task: TaskName,
        error: Error,
        extra: u32,
        now: MonoTime,
    ) -> (u64, Event) {
        self.next_seq += 1;
        let seq = self.next_seq;
        let (entry, entry_seq) = self.by_task.entry(task).or_insert_with(|| {
            (
                BackgroundError {
                    task,
                    error: error.clone(),
                    failures: 0,
                    since: now,
                },
                seq,
            )
        });
        *entry_seq = seq;
        entry.error = error.clone();
        entry.failures = entry.failures.saturating_add(1).saturating_add(extra);
        let failures = entry.failures;
        (
            seq,
            Event::TaskFailed {
                task,
                error,
                failures,
            },
        )
    }

    /// The number of `task`'s record, if it has one.
    fn seq_of(&self, task: TaskName) -> Option<u64> {
        self.by_task.get(&task).map(|(_, seq)| *seq)
    }

    /// Removes `task`'s record if it is still record `seq` (none to `seq: None`: any) and
    /// is not a panic's (a dead task has no later step; review of 30b, D2).
    fn clear(&mut self, task: TaskName, seq: Option<u64>) -> Option<Event> {
        if seq.is_some_and(|seq| self.seq_of(task) != Some(seq)) {
            return None;
        }
        if self
            .by_task
            .get(&task)
            .is_some_and(|(b, _)| matches!(b.error, Error::TaskPanicked { .. }))
        {
            return None;
        }
        self.retry_at.remove(&task);
        self.by_task
            .remove(&task)
            .map(|(b, _)| Event::TaskRecovered {
                task,
                failures: b.failures,
            })
    }
}

impl EngineInner {
    /// The background tasks' unresolved failures, by task name (ADR-0042 decision 4): each
    /// was recorded by a failing step and is cleared by a later successful step of the same
    /// task. GC cannot fail (`gc` returns no error).
    pub fn background_errors(&self) -> Vec<BackgroundError> {
        rizzdb_sync::sync::lock(&self.tasks.errors)
            .by_task
            .values()
            .map(|(b, _)| b.clone())
            .collect()
    }

    /// Task `task`'s unresolved error, if any.
    pub(crate) fn background_error(&self, task: TaskName) -> Option<Error> {
        rizzdb_sync::sync::lock(&self.tasks.errors)
            .by_task
            .get(&task)
            .map(|(b, _)| b.error.clone())
    }

    /// Records a failed step of `task` (I3: before the step returns): `error`, and `extra`
    /// further errors the same step met; sends [`Event::TaskFailed`].
    pub(crate) fn record_failure(&self, task: TaskName, error: Error, extra: u32) {
        let event = self.note_failure(task, error, extra);
        self.send_event(&event);
    }

    /// [`Self::record_failure`], then [`Self::record_success`] with `resolved` for the record
    /// just made: a step whose failure a concurrent step of the same task already resolved
    /// (that step's success cleared before this record was made) leaves no stale record
    /// (review of 30b, D1).
    pub(crate) fn record_failure_unless(
        &self,
        task: TaskName,
        error: Error,
        extra: u32,
        resolved: impl FnOnce() -> bool,
    ) {
        let now = self.clock().now();
        let (seq, event) =
            rizzdb_sync::sync::lock(&self.tasks.errors).note_failure(task, error, extra, now);
        self.send_event(&event);
        if resolved()
            && let Some(event) = rizzdb_sync::sync::lock(&self.tasks.errors).clear(task, Some(seq))
        {
            self.send_event(&event);
        }
    }

    /// Records a failed step of `task` without sending the event (a caller holding an engine
    /// lock sends it with [`Self::send_event`] once released).
    pub(crate) fn note_failure(&self, task: TaskName, error: Error, extra: u32) -> Event {
        let now = self.clock().now();
        rizzdb_sync::sync::lock(&self.tasks.errors)
            .note_failure(task, error, extra, now)
            .1
    }

    /// Like [`Self::note_failure`], also recording an exponential retry backoff (`retry_after`)
    /// for `task` so repeated background failures (such as `ENOSPC`) do not spin tightly.
    pub(crate) fn note_failure_with_backoff(
        &self,
        task: TaskName,
        error: Error,
        base: std::time::Duration,
    ) -> (Event, MonoTime) {
        let now = self.clock().now();
        let mut map = rizzdb_sync::sync::lock(&self.tasks.errors);
        let (_, event) = map.note_failure(task, error, 0, now);
        let failures = map.by_task.get(&task).map_or(1, |(b, _)| b.failures.max(1));
        let at = crate::lsm::retry_after(now, base, failures);
        map.retry_at.insert(task, at);
        (event, at)
    }

    /// When a failed background task may retry after backoff, if any.
    pub(crate) fn task_retry_at(&self, task: TaskName) -> Option<MonoTime> {
        rizzdb_sync::sync::lock(&self.tasks.errors)
            .retry_at
            .get(&task)
            .copied()
    }

    /// Clears `task`'s recorded failure without sending the event (see
    /// [`Self::note_failure`]).
    pub(crate) fn note_success(&self, task: TaskName) -> Option<Event> {
        rizzdb_sync::sync::lock(&self.tasks.errors).clear(task, None)
    }

    /// Sends `event` (no engine lock held).
    pub(crate) fn send_event(&self, event: &Event) {
        self.config.events.event(event);
    }

    /// A successful step of `task`: clears its recorded failure, if any, when `resolved`
    /// confirms that nothing of it is pending (evaluated only then), and sends
    /// [`Event::TaskRecovered`]. A failure recorded while `resolved` is evaluated is kept.
    pub(crate) fn record_success(&self, task: TaskName, resolved: impl FnOnce() -> bool) {
        let Some(seq) = rizzdb_sync::sync::lock(&self.tasks.errors).seq_of(task) else {
            return;
        };
        if !resolved() {
            return;
        }
        let removed = rizzdb_sync::sync::lock(&self.tasks.errors).clear(task, Some(seq));
        if let Some(event) = removed {
            self.send_event(&event);
        }
    }

    /// Forgets `task`'s recorded failure without an event (a task that ended for good).
    pub(crate) fn forget_failure(&self, task: TaskName) {
        rizzdb_sync::sync::lock(&self.tasks.errors)
            .by_task
            .remove(&task);
    }
}

/// The default sink: one line per failure, recovery and failed close on stderr.
#[derive(Clone, Copy, Debug, Default)]
pub struct StderrSink;

impl EventSink for StderrSink {
    fn event(&self, event: &Event) {
        if let Some(line) = event.line() {
            eprintln!("rizzdb: {line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_read_as_one_line() {
        let failed = Event::TaskFailed {
            task: TaskName::Checkpoint,
            error: Error::Poisoned,
            failures: 2,
        };
        assert_eq!(
            failed.line().unwrap(),
            format!(
                "background task checkpoint failed (2 in a row): {}",
                Error::Poisoned
            )
        );
        assert_eq!(
            Event::TaskRecovered {
                task: TaskName::WalSpare,
                failures: 3
            }
            .line()
            .as_deref(),
            Some("background task WAL spare recovered after 3 failures")
        );
        assert_eq!(Event::Closed { error: None }.line(), None);
        assert!(
            Event::Closed {
                error: Some(Error::Closed)
            }
            .line()
            .unwrap()
            .starts_with("closed by drop: ")
        );
    }
}
