//! Loom models of the engine's close (docs/internals/mvcc-and-transactions.md), driving the real [`CloseState`]
//! (the `closed` flag and the storage gate) through the `rizzdb_sync::sync` shims. The WAL and
//! the storage are modelled by one log of events under a loom mutex that stands for the commit
//! section; `Engine::drop` by `close()`, the join of the tasks and the seal in that section.
//!
//! - `close_races_commit`: one commit (its entry check, a help step under the gate, the check
//!   in the section and the append) races the close. Either the commit returns `Ok` and its
//!   frame precedes the seal, or it returns `Closed` and appended nothing; no help step runs
//!   after the barrier, and the close always completes (a deadlock fails the model).
//! - `close_races_task_entry`: a task between its check of `closed` and its acquisition of the
//!   gate, and the close joining it: the join never deadlocks, no storage step starts after
//!   the barrier, and every step precedes the seal.

#![allow(clippy::unwrap_used)]

use rizzdb_core::{Error, Result};

use super::CloseState;
use rizzdb_sync::sync::{Arc, AtomicBool, Mutex, Ordering, lock};

/// What the modelled engine did, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    /// A help step's (or a task step's) storage work, under the gate.
    Storage,
    /// The close's barrier passed (`CloseState::close` returned).
    Barrier,
    /// A commit's WAL frame.
    Frame,
    /// The WAL's seal.
    Seal,
}

/// The modelled engine: the close's state and the event log (the commit section's mutex).
struct Model {
    close: CloseState,
    log: Mutex<Vec<Event>>,
}

impl Model {
    fn new() -> Self {
        Self {
            close: CloseState::default(),
            log: Mutex::new(Vec::new()),
        }
    }

    /// A storage step under the gate (a committer's help, or a task step).
    fn storage_step(&self) -> Result<()> {
        let _gate = self.close.enter()?;
        lock(&self.log).push(Event::Storage);
        Ok(())
    }

    /// A commit: the entry check, one help step, then the check in the section before the
    /// append (the three points of the spec's committer).
    fn commit(&self) -> Result<()> {
        self.close.check()?;
        self.storage_step()?;
        let mut section = lock(&self.log);
        self.close.check()?;
        section.push(Event::Frame);
        Ok(())
    }

    /// `Engine::drop`: the close (flag and barrier), then `join` (stop the tasks), then the
    /// seal in the commit section.
    fn drop_engine(&self, join: impl FnOnce()) {
        self.close.close();
        lock(&self.log).push(Event::Barrier);
        join();
        lock(&self.log).push(Event::Seal);
    }
}

/// The position of the first `e` in `log`.
fn position(log: &[Event], e: Event) -> Option<usize> {
    log.iter().position(|x| *x == e)
}

#[test]
fn loom_close_races_commit() {
    rizzdb_sync::sync::check_model("close_races_commit", 4, || {
        let model = Arc::new(Model::new());
        let m = model.clone();
        let committer = loom::thread::spawn(move || m.commit());
        model.drop_engine(|| {});
        let result = committer.join().unwrap();
        let log = lock(&model.log).clone();
        let barrier = position(&log, Event::Barrier).unwrap();
        let seal = position(&log, Event::Seal).unwrap();
        assert_eq!(seal, log.len() - 1, "nothing follows the seal: {log:?}");
        if let Some(storage) = position(&log, Event::Storage) {
            assert!(storage < barrier, "no help step after the barrier: {log:?}");
        }
        match result {
            Ok(()) => {
                let frame = position(&log, Event::Frame).unwrap();
                assert!(
                    frame < seal,
                    "an acknowledged frame precedes the seal: {log:?}"
                );
            }
            Err(Error::Closed) => {
                assert_eq!(
                    position(&log, Event::Frame),
                    None,
                    "nothing appended: {log:?}"
                );
            }
            Err(e) => panic!("unexpected error {e:?}"),
        }
    });
}

#[test]
fn loom_close_races_task_entry() {
    rizzdb_sync::sync::check_model("close_races_task_entry", 4, || {
        let model = Arc::new(Model::new());
        let stop = Arc::new(AtomicBool::new(false));
        let (m, s) = (model.clone(), stop.clone());
        // A task of two steps at most (its executor loop): it checks its stop flag, then
        // enters the gate (reading `closed` before and after the acquisition).
        let task = loom::thread::spawn(move || {
            for _ in 0..2 {
                if s.load(Ordering::Acquire) || m.storage_step().is_err() {
                    return;
                }
            }
        });
        model.drop_engine(|| {
            // `stop_tasks`: the task's stop flag, then the join (after the barrier: holding the
            // gate's exclusive side here would deadlock with a task blocked on its shared side).
            stop.store(true, Ordering::Release);
            task.join().unwrap();
        });
        let log = lock(&model.log).clone();
        let barrier = position(&log, Event::Barrier).unwrap();
        assert!(
            log[barrier + 1..].iter().all(|e| *e != Event::Storage),
            "no storage step starts after the barrier: {log:?}"
        );
        assert_eq!(log.last(), Some(&Event::Seal), "{log:?}");
    });
}

/// Online backup `FileHold` racing retired-file cleanup and engine close (`docs/internals/mvcc-and-transactions.md`, `docs/internals/storage-and-wal.md`):
/// a backup thread enters `CloseState`, takes a `Checkpointer::hold()`, verifies the held file on
/// disk while a concurrent maintenance worker retires that file and runs `cleanup()`, and races
/// `CloseState::close()`.
#[test]
fn loom_backup_hold_races_cleanup_and_close() {
    use rizzdb_core::{Timestamp, TxnId};
    use rizzdb_log::checkpoint::bootstrap;
    use rizzdb_log::components::write_system_file;
    use rizzdb_log::files::{FileKind, file_name};
    use rizzdb_log::manifest::{EditOp, ManifestEdit};
    use rizzdb_log::{CatalogHistory, Checkpointer, SimVfs, Vfs};

    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(2);
    rizzdb_sync::sync::check_builder("backup_hold_races_cleanup_and_close", builder, 4, || {
        let sim = SimVfs::new(19);
        let vfs: std::sync::Arc<dyn Vfs> = std::sync::Arc::new(sim.clone());
        let ckpt = bootstrap(std::sync::Arc::clone(&vfs)).unwrap();

        let close = Arc::new(CloseState::default());
        let manifest = Arc::new(Mutex::new(ckpt));

        // Backup thread: enters CloseState gate, acquires FileHold under manifest mutex, reads
        // its held manifest's system file outside manifest mutex, then drops FileHold.
        let (cb, mb, sb) = (close.clone(), manifest.clone(), sim.clone());
        let backup = loom::thread::spawn(move || -> Result<bool> {
            let _gate = cb.enter()?;
            let hold = lock(&mb).hold();
            let held_id = hold.manifest().system.file.unwrap().id;
            let held_file = file_name(held_id, FileKind::System);
            let present = sb.exists(&held_file).unwrap();
            drop(hold);
            Ok(present)
        });

        // Maintenance / checkpoint cleanup thread: enters CloseState gate, installs new system
        // file retiring the prior one, yields, and runs `cleanup()` in a second manifest hold.
        let (cm, mm, vm) = (close.clone(), manifest.clone(), std::sync::Arc::clone(&vfs));
        let maint = loom::thread::spawn(move || {
            let Ok(_gate) = cm.enter() else {
                return;
            };
            {
                let mut guard: rizzdb_sync::sync::MutexGuard<'_, Checkpointer> = lock(&mm);
                let next_id = guard.allocate().unwrap();
                let sys = write_system_file(
                    vm.as_ref(),
                    next_id,
                    Timestamp::new(2),
                    TxnId::new(1),
                    &CatalogHistory::default(),
                )
                .unwrap();
                vm.sync_dir().unwrap();
                let out = guard
                    .install_edit(&ManifestEdit::new(vec![EditOp::Checkpoint {
                        checkpoint_ts: Timestamp::new(2),
                        system: sys,
                    }]))
                    .unwrap();
                guard.retire_queue().retire_all(out.unreferenced);
            }
            lock(&mm).cleanup();
        });

        close.close();
        maint.join().unwrap();
        match backup.join().unwrap() {
            Ok(present) => assert!(present, "held file vanished during live backup"),
            Err(Error::Closed) => {}
            Err(other) => panic!("unexpected backup error: {other:?}"),
        }
        assert!(matches!(close.check(), Err(Error::Closed)));
    });
}
