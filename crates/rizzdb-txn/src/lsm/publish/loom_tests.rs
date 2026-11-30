//! Loom models 1–4, 6 and 7 of the LSM publication protocols (Phase 13b, "Concurrency"),
//! driving the real [`Publisher`] (the root cell and the `install` mutex through the
//! `rizzdb_base::sync` shim) with abstract sources: a memtable is the list of commit timestamps it
//! holds, a frozen memtable that list plus its token, a version a list of runs. Each model has
//! a `should_panic` twin with the protocol broken the way the spec names (the must-fail
//! checks, run with every loom pass).

#![allow(clippy::unwrap_used)]

use rizzdb_core::Timestamp;

use super::{Publisher, Sources, Tokened};
use crate::loom_read_guard::{Guarded, exact_or_too_old};
use rizzdb_base::locks::LockStats;
use rizzdb_base::sync::{Arc, AtomicU64, Mutex, Ordering, lock};

#[derive(Clone, Debug, Default)]
struct Mem(Vec<u64>);

struct Fz {
    mem: Vec<u64>,
    token: u64,
}

impl Tokened for Fz {
    fn token(&self) -> u64 {
        self.token
    }
}

/// Runs, each the commit timestamps of its entries (one key).
#[derive(Clone, Debug, Default)]
struct Ver(Vec<Arc<Run>>);

#[derive(Debug)]
struct Run {
    id: u64,
    entries: Vec<u64>,
    files: Option<Arc<Files>>,
}

type Root = Sources<Mem, Fz, Ver>;

fn publisher(version: Ver) -> std::sync::Arc<Publisher<Mem, Fz, Ver>> {
    std::sync::Arc::new(Publisher::new(Sources {
        mem: Mem::default(),
        frozen: std::sync::Arc::new([]),
        version: std::sync::Arc::new(version),
        uninstalled: 0,
    }))
}

fn holds(root: &Root, ts: u64) -> bool {
    root.mem.0.contains(&ts)
        || root.frozen.iter().any(|f| f.mem.contains(&ts))
        || root.version.0.iter().any(|r| r.entries.contains(&ts))
}

fn builder() -> loom::model::Builder {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(3);
    b
}

/// Model 1: a reader (`applied` → root → point read) against a commit that then freezes and
/// a flush install of the frozen memtable: the reader always finds the committed entry (in
/// the active memtable, the frozen one or the level-0 run). The flush builds its version from
/// the root (versions change only under the manifest mutex) and publishes it with the frozen
/// memtable removed in **one** swap; with `two_swaps` it removes the memtable first.
fn reader_sees_frozen_or_flushed(two_swaps: bool) {
    builder().check(move || {
        let locks = std::sync::Arc::new(LockStats::default());
        let p = publisher(Ver::default());
        let applied = Arc::new(AtomicU64::new(0));
        let (wp, wl, wa) = (p.clone(), locks.clone(), applied.clone());
        let writer = loom::thread::spawn(move || {
            drop(wp.publish_mem(&wl, Mem(vec![1]), None));
            wa.store(1, Ordering::Release);
            let frozen = std::sync::Arc::new(Fz {
                mem: vec![1],
                token: 7,
            });
            drop(wp.publish_mem(&wl, Mem::default(), Some(frozen)));
        });
        let (fp, fl) = (p.clone(), locks.clone());
        let flusher = loom::thread::spawn(move || {
            let root = fp.load(&fl);
            let Some(f) = root.frozen.last() else {
                return;
            };
            let mut runs = root.version.0.clone();
            runs.insert(
                0,
                Arc::new(Run {
                    id: 1,
                    entries: f.mem.clone(),
                    files: None,
                }),
            );
            let token = f.token;
            drop(root);
            if two_swaps {
                let old = (*fp.load(&fl).version).clone();
                drop(fp.swap_version(&fl, old, Some(token), 0));
                drop(fp.swap_version(&fl, Ver(runs), None, 0));
            } else {
                drop(fp.swap_version(&fl, Ver(runs), Some(token), 0));
            }
        });
        let seen = applied.load(Ordering::Acquire);
        let root = p.load(&locks);
        if seen >= 1 {
            assert!(holds(&root, 1), "commit 1 is in no source");
        }
        drop(root);
        writer.join().unwrap();
        flusher.join().unwrap();
        assert!(holds(&p.load(&locks), 1));
    });
}

#[test]
fn loom_lsm_reader_sees_frozen_or_flushed() {
    reader_sees_frozen_or_flushed(false);
}

/// Must-fail check of model 1: a flush that removes the frozen memtable and publishes the run
/// in two swaps exposes a root without the entry.
#[test]
#[should_panic(expected = "commit 1 is in no source")]
fn loom_lsm_reader_sees_frozen_or_flushed_must_fail() {
    reader_sees_frozen_or_flushed(true);
}

/// Model 2: a commit publication (writer → `install` → root, then `applied`) against a
/// compaction install (`install` → new version): the final root holds the latest memtable
/// and the new version, and no reader sees a root missing an entry `≤ applied`. With `stale`
/// the installer builds its root from a root loaded **before** taking `install`.
fn install_never_loses_a_commit(stale: bool) {
    builder().check(move || {
        let locks = std::sync::Arc::new(LockStats::default());
        let p = publisher(Ver::default());
        let applied = Arc::new(AtomicU64::new(0));
        let (cp, cl, ca) = (p.clone(), locks.clone(), applied.clone());
        let committer = loom::thread::spawn(move || {
            drop(cp.publish_mem(&cl, Mem(vec![1]), None));
            ca.store(1, Ordering::Release);
        });
        let (kp, kl) = (p.clone(), locks.clone());
        let compactor = loom::thread::spawn(move || {
            let version = Ver(vec![Arc::new(Run {
                id: 9,
                entries: vec![],
                files: None,
            })]);
            if stale {
                let cur = kp.root.load(&kl);
                let guard = kl.lock(&kp.install, rizzdb_base::locks::LockClass::Lsm);
                let next = Sources {
                    mem: cur.mem.clone(),
                    frozen: cur.frozen.clone(),
                    version: std::sync::Arc::new(version),
                    uninstalled: 0,
                };
                drop(kp.root.swap(&kl, Arc::new(next)));
                drop(guard);
            } else {
                drop(kp.swap_version(&kl, version, None, 0));
            }
        });
        let seen = applied.load(Ordering::Acquire);
        let root = p.load(&locks);
        if seen >= 1 {
            assert!(root.mem.0.contains(&1), "a root lost commit 1");
        }
        drop(root);
        committer.join().unwrap();
        compactor.join().unwrap();
        let root = p.load(&locks);
        assert!(root.mem.0.contains(&1), "a root lost commit 1");
        assert_eq!(root.version.0.len(), 1, "the new version");
    });
}

#[test]
fn loom_lsm_install_never_loses_a_commit() {
    install_never_loses_a_commit(false);
}

/// Must-fail check of model 2: an installer building from a root loaded before `install`.
#[test]
#[should_panic(expected = "a root lost commit 1")]
fn loom_lsm_install_never_loses_a_commit_must_fail() {
    install_never_loses_a_commit(true);
}

/// Model 3 (the Phase 10 read-guard model with a compaction): one key with versions at 2 and
/// 3 in a run; the reader's pin at 2 (`visible_ts` 3). GC excludes the pin, computes the
/// horizon (3), raises the authority's lower bound; a compaction reads the bound (Acquire) and
/// drops the version at 2 (the newest at or below the bound is 3), published through the root
/// cell. The reader returns the version at 2 or `SnapshotTooOld`, never "no version". Without
/// the leave check (`leave = false`) it can return the pruned state.
fn excluded_reader_never_returns_gc_data(leave: bool) {
    builder().check(move || {
        let locks = std::sync::Arc::new(LockStats::default());
        let p = publisher(Ver(vec![Arc::new(Run {
            id: 1,
            entries: vec![3, 2],
            files: None,
        })]));
        let lower = Arc::new(AtomicU64::new(0));
        let guarded = Guarded::new(2, 3);
        let (gp, gl, glower, g) = (p.clone(), locks.clone(), lower.clone(), guarded.clone());
        let gc = loom::thread::spawn(move || {
            let h = g.exclude_and_horizon();
            glower.fetch_max(h.get(), Ordering::AcqRel);
            // The compaction: H read once at its start.
            let horizon = glower.load(Ordering::Acquire);
            let root = gp.load(&gl);
            let kept: Vec<Arc<Run>> = root
                .version
                .0
                .iter()
                .map(|r| {
                    let newest_at_or_below =
                        r.entries.iter().copied().filter(|t| *t <= horizon).max();
                    Arc::new(Run {
                        id: 2,
                        entries: r
                            .entries
                            .iter()
                            .copied()
                            .filter(|t| *t > horizon || Some(*t) == newest_at_or_below)
                            .collect(),
                        files: None,
                    })
                })
                .collect();
            drop(root);
            drop(gp.swap_version(&gl, Ver(kept), None, 0));
        });
        let at = guarded.at().get();
        let read = || {
            let root = p.load(&locks);
            root.version
                .0
                .iter()
                .flat_map(|r| r.entries.iter().copied())
                .filter(|t| *t <= at)
                .max()
        };
        let outcome = if leave {
            guarded.read(read)
        } else {
            guarded.read_without_leave(read)
        };
        exact_or_too_old(outcome, |v| {
            assert_eq!(v, Some(2), "the reader returned GC'd data");
        });
        gc.join().unwrap();
        assert_eq!(guarded.at(), Timestamp::new(2));
    });
}

#[test]
fn loom_lsm_excluded_reader_never_returns_gc_data() {
    excluded_reader_never_returns_gc_data(true);
}

/// Must-fail check of model 3: without the leave check.
#[test]
#[should_panic(expected = "the reader returned GC'd data")]
fn loom_lsm_excluded_reader_never_returns_gc_data_must_fail() {
    excluded_reader_never_returns_gc_data(false);
}

/// The directory of model 4: live files, the retire queue and the ids the current manifest
/// names; `direct` makes a handle's drop delete its file (the broken variant).
#[derive(Debug)]
struct Files {
    live: Mutex<Vec<u64>>,
    retired: Mutex<Vec<u64>>,
    manifest: Mutex<Vec<u64>>,
    direct: bool,
}

impl Files {
    /// `Checkpointer::cleanup`: deletes a retired id only if the manifest does not name it.
    fn cleanup(&self) {
        let retired: Vec<u64> = lock(&self.retired).drain(..).collect();
        let named = lock(&self.manifest).clone();
        for id in retired {
            if !named.contains(&id) {
                lock(&self.live).retain(|f| *f != id);
            }
        }
    }

    fn read(&self, id: u64) {
        assert!(lock(&self.live).contains(&id), "read of deleted file {id}");
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        if let Some(files) = &self.files {
            if files.direct {
                lock(&files.live).retain(|f| *f != self.id);
            } else {
                lock(&files.retired).push(self.id);
            }
        }
    }
}

/// Model 4: readers holding roots, a compaction install, handle drops and cleanup: no read
/// of a deleted file, and no file the manifest names is deleted. The compaction is a trivial
/// move of run 1 whose installer opened a second handle of the same file (the defensive case:
/// two handles of one file must be safe), plus a new run 2; the old root's handle of run 1
/// drops. With `direct` deletion in `Drop` the file the new root and the manifest still name is
/// removed.
fn run_file_deleted_only_when_unreachable(direct: bool) {
    builder().check(move || {
        let locks = std::sync::Arc::new(LockStats::default());
        let files = Arc::new(Files {
            live: Mutex::new(vec![1]),
            retired: Mutex::new(Vec::new()),
            manifest: Mutex::new(vec![1]),
            direct,
        });
        let run = |id, files: &Arc<Files>| {
            Arc::new(Run {
                id,
                entries: vec![1],
                files: Some(files.clone()),
            })
        };
        let p = publisher(Ver(vec![run(1, &files)]));
        let (kp, kl, kf) = (p.clone(), locks.clone(), files.clone());
        let compactor = loom::thread::spawn(move || {
            lock(&kf.live).push(2);
            *lock(&kf.manifest) = vec![1, 2]; // the durable install first
            let version = Ver(vec![run(1, &kf), run(2, &kf)]);
            drop(kp.swap_version(&kl, version, None, 0));
            kf.cleanup();
        });
        let (rp, rl, rf) = (p.clone(), locks.clone(), files.clone());
        let reader = loom::thread::spawn(move || {
            let root = rp.load(&rl);
            for r in &root.version.0 {
                rf.read(r.id);
            }
        });
        compactor.join().unwrap();
        reader.join().unwrap();
        files.cleanup();
        let root = p.load(&locks);
        for r in &root.version.0 {
            files.read(r.id);
        }
        for id in lock(&files.manifest).iter() {
            assert!(lock(&files.live).contains(id), "read of deleted file {id}");
        }
    });
}

#[test]
fn loom_run_file_deleted_only_when_unreachable() {
    run_file_deleted_only_when_unreachable(false);
}

/// Must-fail check of model 4: a handle's `Drop` deleting its file directly.
#[test]
#[should_panic(expected = "read of deleted file")]
fn loom_run_file_deleted_only_when_unreachable_must_fail() {
    run_file_deleted_only_when_unreachable(true);
}

/// Model 6 (review 13b-7): `retained_values` loads `applied` (Acquire) **before** the root,
/// against a commit publication (root, then `applied` Release): the values reflect every
/// commit at or below the returned `applied_through`. With the root loaded first they may not.
fn retained_values_capture_is_covered(applied_first: bool) {
    builder().check(move || {
        let locks = std::sync::Arc::new(LockStats::default());
        let p = publisher(Ver::default());
        let applied = Arc::new(AtomicU64::new(0));
        let (cp, cl, ca) = (p.clone(), locks.clone(), applied.clone());
        let committer = loom::thread::spawn(move || {
            drop(cp.publish_mem(&cl, Mem(vec![1]), None));
            ca.store(1, Ordering::Release);
            drop(cp.publish_mem(&cl, Mem(vec![1, 2]), None));
            ca.store(2, Ordering::Release);
        });
        let (through, root) = if applied_first {
            let a = applied.load(Ordering::Acquire);
            (a, p.load(&locks))
        } else {
            let r = p.load(&locks);
            (applied.load(Ordering::Acquire), r)
        };
        for ts in 1..=through {
            assert!(
                root.mem.0.contains(&ts),
                "commit {ts} ≤ applied_through missing"
            );
        }
        drop(root);
        committer.join().unwrap();
    });
}

#[test]
fn loom_retained_values_capture_is_covered() {
    retained_values_capture_is_covered(true);
}

/// Must-fail check of model 6: the root loaded before `applied`.
#[test]
#[should_panic(expected = "applied_through missing")]
fn loom_retained_values_capture_is_covered_must_fail() {
    retained_values_capture_is_covered(false);
}

/// Model 7 (Phase 23, `index_added`): an index tree (here the run 100) joins the version in the
/// DDL's drained section while a compaction or flush install, which built its version from an
/// older root, swaps it in. The install finishes its version under `install` from the current
/// one (`swap_version_with`, `Version::with_trees_of`), so the final root keeps the tree. With
/// `stale` the install swaps its prebuilt version as it is.
fn index_tree_survives_an_install(stale: bool) {
    builder().check(move || {
        let locks = std::sync::Arc::new(LockStats::default());
        let p = publisher(Ver::default());
        let tree = || {
            Arc::new(Run {
                id: 100,
                entries: vec![],
                files: None,
            })
        };
        let (ap, al) = (p.clone(), locks.clone());
        let ddl = loom::thread::spawn(move || {
            drop(ap.publish_mem_and_version(&al, Mem(vec![]), |v: &Ver| {
                let mut v = v.clone();
                if v.0.iter().all(|r| r.id != 100) {
                    v.0.push(tree());
                }
                v
            }));
        });
        let (kp, kl) = (p.clone(), locks.clone());
        let installer = loom::thread::spawn(move || {
            let built = Ver(vec![Arc::new(Run {
                id: 9,
                entries: vec![],
                files: None,
            })]);
            if stale {
                drop(kp.swap_version(&kl, built, None, 0));
            } else {
                drop(kp.swap_version_with(
                    &kl,
                    |cur: &Ver| {
                        let mut v = built;
                        v.0.extend(cur.0.iter().filter(|r| r.id >= 100).cloned());
                        v
                    },
                    None,
                    0,
                ));
            }
        });
        ddl.join().unwrap();
        installer.join().unwrap();
        let root = p.load(&locks);
        assert!(
            root.version.0.iter().any(|r| r.id == 100),
            "an install lost the index tree"
        );
        assert!(
            root.version.0.iter().any(|r| r.id == 9),
            "the install's version"
        );
    });
}

#[test]
fn loom_lsm_index_tree_survives_an_install() {
    index_tree_survives_an_install(false);
}

/// Must-fail check of model 7: an install swapping its prebuilt version.
#[test]
#[should_panic(expected = "an install lost the index tree")]
fn loom_lsm_index_tree_survives_an_install_must_fail() {
    index_tree_survives_an_install(true);
}
