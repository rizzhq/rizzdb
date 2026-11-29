//! Background events (ADR 0042 decision 5; Phase 30b item 6): the engine reports what its
//! background tasks did wrong, and what a `Drop` without `Engine::close` found, through
//! [`EngineConfig::events`](crate::EngineConfig::events) instead of a logging dependency. The
//! default sink writes one line per event to stderr; an embedder maps events to its logger.
//! The spec's other events (flush, compaction, checkpoint, GC pass) are cut (decision-log row
//! 128). Events are sent with no engine lock held.

use nexdb_core::Error;

use crate::TaskName;

/// Receives the engine's events (any thread; no engine lock is held during the call).
pub trait EventSink: Send + Sync {
    /// One event.
    fn event(&self, event: &Event);
}

/// What the engine reports.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    /// A step of background task `task` failed with `error`, its `failures`-th consecutive
    /// failure; the engine's background errors hold it until a step of the same task
    /// succeeds.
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
