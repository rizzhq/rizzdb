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
    /// Runs `task` repeatedly until it returns [`Step::Done`], its handle is stopped, or the
    /// executor shuts down.
    fn spawn(&self, task: Box<dyn FnMut() -> Step + Send>) -> TaskHandle;
    /// Stops all tasks and waits for them, except when called from one of its own threads.
    fn shutdown(&self);
}

/// Stops one spawned task (and waits for it); stopping one task leaves the executor's other
/// tasks running, so one executor can serve several engines one after another or at once.
pub struct TaskHandle(Option<Box<dyn FnOnce() + Send + Sync>>);

impl TaskHandle {
    /// A handle whose `stop` runs `stop` once.
    pub fn new(stop: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self(Some(Box::new(stop)))
    }

    /// Stops the task and waits for it (unless called from the task's own thread).
    pub fn stop(&mut self) {
        if let Some(stop) = self.0.take() {
            stop();
        }
    }
}

impl std::fmt::Debug for TaskHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskHandle")
            .field("running", &self.0.is_some())
            .finish()
    }
}

/// One thread per task; sleeps 1 ms after an idle step; keeps a task's panic message instead
/// of losing it; stops and joins its threads on shutdown or drop.
#[derive(Debug, Default)]
pub struct ThreadExecutor {
    stop: Arc<AtomicBool>,
    panics: Arc<Mutex<Vec<String>>>,
    threads: Mutex<Vec<Joinable>>,
}

/// A task thread, joined by whoever stops it first (its handle or `shutdown`).
type Joinable = Arc<Mutex<Option<JoinHandle<()>>>>;

/// Joins the thread unless it is the current one or already joined.
fn join(handle: &Joinable) {
    let mut slot = handle
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if slot
        .as_ref()
        .is_some_and(|h| h.thread().id() != std::thread::current().id())
        && let Some(h) = slot.take()
    {
        let _ = h.join();
    }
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
    fn spawn(&self, mut task: Box<dyn FnMut() -> Step + Send>) -> TaskHandle {
        let (stop, panics) = (self.stop.clone(), self.panics.clone());
        let own_stop = Arc::new(AtomicBool::new(false));
        let task_stop = own_stop.clone();
        let handle = std::thread::spawn(move || {
            while !stop.load(Ordering::Acquire) && !task_stop.load(Ordering::Acquire) {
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
        let handle = Arc::new(Mutex::new(Some(handle)));
        self.threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(handle.clone());
        TaskHandle::new(move || {
            own_stop.store(true, Ordering::Release);
            join(&handle);
        })
    }

    fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        let handles: Vec<_> = self
            .threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect();
        for handle in &handles {
            join(handle);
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

    #[test]
    fn stopping_one_task_leaves_the_others_running() {
        let ex = ThreadExecutor::new();
        let (a, b) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (a2, b2) = (a.clone(), b.clone());
        let mut first = ex.spawn(Box::new(move || {
            a2.fetch_add(1, Ordering::AcqRel);
            Step::Idle
        }));
        let _second = ex.spawn(Box::new(move || {
            b2.fetch_add(1, Ordering::AcqRel);
            Step::Idle
        }));
        first.stop();
        let stopped_at = a.load(Ordering::Acquire);
        let before = b.load(Ordering::Acquire);
        for _ in 0..1000 {
            if b.load(Ordering::Acquire) > before + 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            b.load(Ordering::Acquire) > before + 2,
            "the second task still runs"
        );
        assert_eq!(
            a.load(Ordering::Acquire),
            stopped_at,
            "the first task stopped"
        );
    }
}
