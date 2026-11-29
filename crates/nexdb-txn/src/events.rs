//! Background events (ADR 0042 decision 5; Phase 30b item 6): the engine reports what its
//! background tasks did wrong, and what a `Drop` without `Engine::close` found, through
//! [`EngineConfig::events`](crate::EngineConfig::events) instead of a logging dependency. The
//! default sink writes one line per event to stderr; an embedder maps events to its logger.
//! The spec's other events (flush, compaction, checkpoint, GC pass) are cut (decision-log row
//! 128). Events are sent with no engine lock held (a task step may hold the close gate's
//! shared side).

use nexdb_core::Error;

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
        }
    }
}

/// A background task's unresolved failure (ADR 0042 decision 4): recorded by the failing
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
pub(crate) type BackgroundErrors =
    nexdb_base::sync::Mutex<std::collections::BTreeMap<TaskName, BackgroundError>>;

impl EngineInner {
    /// The background tasks' unresolved failures, by task name (ADR 0042 decision 4): each
    /// was recorded by a failing step and is cleared by a later successful step of the same
    /// task. GC cannot fail (`gc` returns no error).
    pub fn background_errors(&self) -> Vec<BackgroundError> {
        nexdb_base::sync::lock(&self.tasks.errors)
            .values()
            .cloned()
            .collect()
    }

    /// Task `task`'s unresolved error, if any.
    pub(crate) fn background_error(&self, task: TaskName) -> Option<Error> {
        nexdb_base::sync::lock(&self.tasks.errors)
            .get(&task)
            .map(|b| b.error.clone())
    }

    /// Records a failed step of `task` (I3: before the step returns): `error`, and `extra`
    /// further errors the same step met; sends [`Event::TaskFailed`].
    pub(crate) fn record_failure(&self, task: TaskName, error: Error, extra: u32) {
        let now = self.clock().now();
        let failures = {
            let mut errors = nexdb_base::sync::lock(&self.tasks.errors);
            let entry = errors.entry(task).or_insert_with(|| BackgroundError {
                task,
                error: error.clone(),
                failures: 0,
                since: now,
            });
            entry.error = error.clone();
            entry.failures = entry.failures.saturating_add(1).saturating_add(extra);
            entry.failures
        };
        self.config.events.event(&Event::TaskFailed {
            task,
            error,
            failures,
        });
    }

    /// A successful step of `task`: clears its recorded failure, if any, when `resolved`
    /// confirms that nothing of it is pending (evaluated only then), and sends
    /// [`Event::TaskRecovered`].
    pub(crate) fn record_success(&self, task: TaskName, resolved: impl FnOnce() -> bool) {
        let recorded = nexdb_base::sync::lock(&self.tasks.errors).contains_key(&task);
        if !recorded || !resolved() {
            return;
        }
        let removed = nexdb_base::sync::lock(&self.tasks.errors).remove(&task);
        if let Some(b) = removed {
            self.config.events.event(&Event::TaskRecovered {
                task,
                failures: b.failures,
            });
        }
    }

    /// Forgets `task`'s recorded failure without an event (a task that ended for good).
    pub(crate) fn forget_failure(&self, task: TaskName) {
        nexdb_base::sync::lock(&self.tasks.errors).remove(&task);
    }
}

/// The default sink: one line per failure, recovery and failed close on stderr.
#[derive(Clone, Copy, Debug, Default)]
pub struct StderrSink;

impl EventSink for StderrSink {
    fn event(&self, event: &Event) {
        if let Some(line) = event.line() {
            eprintln!("nexdb: {line}");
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
