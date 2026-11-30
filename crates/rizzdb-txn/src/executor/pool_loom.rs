//! Loom model of the worker pool (Phase 30b spec, "Concurrency"): park, wake and the worker
//! loop of the real [`Shared`] with two workers and one task, **without the tick** (the tick
//! is the second line of defence, not the argument).
//!
//! The task has no work at first, so its first step may park it. The test thread then gives it
//! work and wakes it, in any interleaving with the workers: before the first step, during it
//! (the step has already read "no work" and returns `Idle`) or after it parked. The task must
//! run again and finish. The test thread waits on the pool's own step notification and fails
//! the model as soon as the task is parked with its work pending (a lost wake: without the
//! tick nothing would ever run it; reported instead of the deadlock, which loom cannot unwind
//! from); a model that never finishes is a loom deadlock. Each step also checks that no other
//! step of the task runs (I2). The must-fail twin drops the wake of a running task (the flag
//! that turns `Idle` into a re-queue): loom finds the lost wake.

#![allow(clippy::unwrap_used)]

use rizzdb_base::clock::SystemClock;
use rizzdb_base::sync::{Arc, AtomicBool, Mutex, Ordering, lock};

use super::{Shared, Status};
use crate::executor::{Step, TaskName};

fn park_wake_tick_free(lose_wakes_while_running: bool) {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.check(move || {
        // The clock is never read: no tick and no timer.
        let shared =
            std::sync::Arc::new(Shared::new(std::sync::Arc::new(SystemClock::new()), None));
        if lose_wakes_while_running {
            shared.lose_wakes_while_running();
        }
        // The task's pending work, under its own mutex (as engine work is under engine locks).
        let work = Arc::new(Mutex::new(0_u32));
        let in_step = Arc::new(AtomicBool::new(false));
        let (w, s) = (work.clone(), in_step.clone());
        let id = shared
            .add(
                TaskName::Checkpoint,
                Box::new(move || {
                    assert!(
                        !s.swap(true, Ordering::SeqCst),
                        "two steps of one task run at once (I2)"
                    );
                    let step = if std::mem::take(&mut *lock(&w)) > 0 {
                        Step::Done
                    } else {
                        Step::Idle
                    };
                    s.store(false, Ordering::SeqCst);
                    step
                }),
            )
            .unwrap();
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let shared = shared.clone();
                loom::thread::spawn(move || shared.run_worker())
            })
            .collect();
        // New work, then its wake (the order every wake point keeps).
        *lock(&work) = 1;
        shared.wake(id, None);
        // Until the task has left the pool (it finished).
        let mut state = lock(&shared.state);
        state.done_waiters += 1;
        while let Some(e) = state.tasks.get(&id) {
            assert!(
                !(e.status == Status::Parked && *lock(&work) > 0),
                "lost wake: the task is parked with its work pending"
            );
            state = shared.done.wait(state).unwrap();
        }
        state.done_waiters -= 1;
        drop(state);
        drop(shared.shutdown());
        for worker in workers {
            worker.join().unwrap();
        }
    });
}

#[test]
fn loom_pool_wake_is_never_lost_without_the_tick() {
    park_wake_tick_free(false);
}

/// Must-fail check: without the woken flag, a wake during the step that returns `Idle` is
/// lost (the task parks with its work pending; every thread waits).
#[test]
#[should_panic(expected = "lost wake")]
fn loom_pool_wake_is_never_lost_without_the_tick_must_fail() {
    park_wake_tick_free(true);
}
