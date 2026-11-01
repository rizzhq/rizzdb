//! Background execution (ADR 0011). Engine code never spawns threads itself; it hands tasks to
//! an [`Executor`]. Deterministic tests use no executor and call `Engine::maintain` directly.

// The thread executor is the only engine code allowed to spawn threads (ADR 0011).
#![allow(clippy::disallowed_methods)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// Result of one task step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Work was done; step again soon.
    Progress,
    /// Nothing to do right now.
    Idle,
    /// The task is finished.
    Done,
}

/// Runs tasks in the background.
pub trait Executor: Send + Sync {
    /// Runs `task` repeatedly until it returns [`Step::Done`] or the executor stops.
    fn spawn(&self, task: Box<dyn FnMut() -> Step + Send>);
    /// Stops all tasks and waits for them, except when called from one of its own threads.
    fn shutdown(&self);
}

/// One thread per task; sleeps 1 ms after an idle step; keeps a task's panic message instead
/// of losing it; stops and joins its threads on shutdown or drop.
#[derive(Debug, Default)]
pub struct ThreadExecutor {
    stop: Arc<AtomicBool>,
    panics: Arc<Mutex<Vec<String>>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl ThreadExecutor {
    /// A new executor.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Panic messages of tasks that panicked.
    pub fn panics(&self) -> Vec<String> {
        self.panics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl Executor for ThreadExecutor {
    fn spawn(&self, mut task: Box<dyn FnMut() -> Step + Send>) {
        let (stop, panics) = (self.stop.clone(), self.panics.clone());
        let handle = std::thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut task)) {
                    Ok(Step::Progress) => {}
                    Ok(Step::Idle) => std::thread::sleep(Duration::from_millis(1)),
                    Ok(Step::Done) => return,
                    Err(panic) => {
                        let message = panic
                            .downcast_ref::<String>()
                            .cloned()
                            .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                            .unwrap_or_else(|| "task panicked".to_owned());
                        panics
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(message);
                        return;
                    }
                }
            }
        });
        self.threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(handle);
    }

    fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        let current = std::thread::current().id();
        let handles: Vec<_> = self
            .threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect();
        for handle in handles {
            if handle.thread().id() != current {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for ThreadExecutor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn runs_until_done_and_captures_panics() {
        let ex = ThreadExecutor::new();
        let count = Arc::new(AtomicUsize::new(0));
        let c = count.clone();
        ex.spawn(Box::new(move || {
            if c.fetch_add(1, Ordering::AcqRel) < 5 {
                Step::Progress
            } else {
                Step::Done
            }
        }));
        ex.spawn(Box::new(|| panic!("boom")));
        for _ in 0..1000 {
            if count.load(Ordering::Acquire) >= 6 && !ex.panics().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(count.load(Ordering::Acquire), 6);
        assert_eq!(ex.panics(), vec!["boom".to_owned()]);
    }
}
