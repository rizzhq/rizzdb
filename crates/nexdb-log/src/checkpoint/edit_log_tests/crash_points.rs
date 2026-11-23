//! Random install sequences with injected manifest faults, crashed at every operation (review
//! of 26a/2–3): recovery chooses at least the last acknowledged state, with its files, also
//! after a second life on a recovered checkpointer.

use super::*;

/// Seeds of `random_crash_points_keep_acknowledged_installs` (each crashes at every operation
/// of its sequence; about 0.4 s per seed in a debug build).
const SEEDS: u64 = 16;

/// Seeds of `crash_recover_crash_keeps_acknowledged_installs` (about 8 s per seed in a debug
/// build: a second life per third operation of the first).
const LIFE_SEEDS: u64 = 3;

/// `m` without its number (a state, wherever it was written).
fn norm(m: &ManifestV2) -> ManifestV2 {
    let mut m = m.clone();
    m.n = 0;
    m
}

/// The fault injected into an install.
#[derive(Clone, Copy, Debug)]
enum Fault {
    None,
    /// The manifest file's sync fails (an append's or a roll's).
    ManifestSync,
    /// A roll's directory sync fails, and so does its file's removal.
    RollDirSyncAndRemove,
    /// One directory sync fails (a roll's, or a synthetic file's).
    DirSync,
}

/// Runs a random sequence of `steps` installs, lease extensions, rejected edits and cleanups
/// on a bootstrapped checkpointer, halting the file system after `halt` operations. Returns
/// the file system, the states a crash may recover (the last acknowledged one and the attempts
/// after it), and the operation count.
fn run(seed: u64, halt: Option<u64>, steps: usize) -> (TestVfs, Vec<ManifestV2>, u64) {
    let vfs = TestVfs::new(seed);
    let c = bootstrap(Arc::new(vfs.clone()), None).unwrap();
    run_from(c, vfs, seed, halt, steps)
}

/// [`run`] on `c`.
fn run_from(
    mut c: Checkpointer,
    vfs: TestVfs,
    seed: u64,
    halt: Option<u64>,
    steps: usize,
) -> (TestVfs, Vec<ManifestV2>, u64) {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    c.set_roll_min(rng.random_range(100..600));
    let start = vfs.sim.ops();
    if let Some(k) = halt {
        vfs.sim.halt_after(k);
    }
    let mut possible = vec![norm(c.current())];
    for _ in 0..steps {
        let choice = rng.random_range(0..10);
        let fault = match rng.random_range(0..12) {
            0 => Fault::ManifestSync,
            1 => Fault::RollDirSyncAndRemove,
            2 => Fault::DirSync,
            _ => Fault::None,
        };
        if rng.random_bool(0.1) {
            c.close_log();
        }
        let pre = (
            c.stats().installs,
            c.stats().failed_installs,
            c.next_id(),
            c.current().clone(),
        );
        let edit: Result<ManifestEdit> = match choice {
            0..=3 => {
                let at = 1 + c.current().checkpoint_ts.get();
                try_replace(&mut c, rng.random_range(0..3), at)
            }
            4 => {
                let a = try_replace(&mut c, 0, 1);
                let b = try_replace(&mut c, 1, 1);
                match (a, b) {
                    (Ok(a), Ok(b)) => {
                        let mut ops = a.ops;
                        ops.extend(b.ops);
                        ops.push(EditOp::NextFileId {
                            next: FileId(c.current().next_file_id.0 + 1),
                        });
                        Ok(ManifestEdit::new(ops))
                    }
                    (Err(e), _) | (_, Err(e)) => Err(e),
                }
            }
            5 => Ok(lease(&c, 3)),
            6 => {
                let t = TableId::new(rng.random_range(0..3));
                if c.current().tables.contains_key(&t) {
                    Ok(ManifestEdit::new(vec![EditOp::RemoveTable { table: t }]))
                } else {
                    Ok(lease(&c, 1))
                }
            }
            7 => {
                let id = c.allocate();
                id.and_then(|id| try_synth(c.vfs.as_ref(), FileKind::System, id))
                    .map(|f| {
                        ManifestEdit::new(vec![EditOp::Checkpoint {
                            checkpoint_ts: Timestamp::new(c.current().checkpoint_ts.get() + 1),
                            system: f,
                        }])
                    })
            }
            8 => {
                let a = try_replace(&mut c, 2, 7);
                if c.stats().installs != pre.0 {
                    possible = vec![norm(c.current())];
                }
                let before = c.current().clone();
                let refs = c.referenced.clone();
                if let Ok(a) = a {
                    let mut ops = a.ops;
                    ops.push(EditOp::NextFileId { next: FileId(5) });
                    ops.push(EditOp::RemoveTable {
                        table: TableId::new(99),
                    });
                    let r = c.install_edit(&ManifestEdit::new(ops));
                    assert!(r.is_err());
                    assert_eq!(c.current(), &before, "undo exact");
                    assert_eq!(c.referenced, refs, "index unchanged");
                }
                c.cleanup();
                continue;
            }
            _ => {
                c.cleanup();
                continue;
            }
        };
        if c.stats().installs != pre.0 {
            possible = vec![norm(c.current())];
        }
        if c.stats().failed_installs != pre.1 {
            let mut m = norm(&pre.3);
            m.next_file_id = FileId(m.next_file_id.0.max(pre.2.0) + FILE_ID_LEASE);
            possible.push(m);
            let mut m = norm(c.current());
            m.next_file_id = FileId(m.next_file_id.0.max(c.next_id().0) + FILE_ID_LEASE);
            possible.push(m);
        }
        let Ok(edit) = edit else { continue };
        match fault {
            Fault::None => {}
            Fault::ManifestSync => vfs.sim.fail_syncs_matching("MANIFEST-"),
            Fault::RollDirSyncAndRemove => {
                vfs.fail_sync_dirs(1);
                vfs.fail_removes(Some("MANIFEST-"));
            }
            Fault::DirSync => vfs.fail_sync_dirs(1),
        }
        let mut attempted = c.current().clone();
        let applies = edit.apply_to(&mut attempted).is_ok();
        let new_files: Vec<(FileId, FileKind)> = {
            let before: std::collections::HashSet<_> =
                c.current().files().map(|(_, f)| f.id).collect();
            attempted
                .files()
                .filter(|(_, f)| !before.contains(&f.id))
                .map(|(k, f)| (f.id, k))
                .collect()
        };
        let refs = c.referenced.clone();
        let before = c.current().clone();
        let result = c.install_edit(&edit);
        vfs.sim.clear_faults();
        vfs.fail_sync_dirs(0);
        vfs.fail_removes(None);
        match result {
            Ok(outcome) => {
                assert!(applies);
                possible = vec![norm(c.current())];
                assert_eq!(norm(c.current()), norm(&attempted));
                assert_eq!(c.referenced, index_of(c.current()), "index consistent");
                c.retire_queue().retire_all(outcome.unreferenced);
            }
            Err(_) => {
                assert_eq!(c.current(), &before, "unchanged on failure");
                assert_eq!(c.referenced, refs, "index unchanged");
                if applies {
                    possible.push(norm(&attempted));
                }
                c.retire_queue().retire_all(new_files);
            }
        }
        if rng.random_bool(0.5) {
            c.cleanup();
        }
    }
    let total = vfs.sim.ops() - start;
    (vfs, possible, total)
}

/// The newest valid manifest of `vfs` is one of `possible`, and its files exist.
fn check(vfs: &SimVfs, possible: &[ManifestV2], ctx: &str) {
    let m = match newest_valid_manifest(vfs, &vfs.list().unwrap()) {
        Ok(Some(AnyManifest::V2(m))) => m,
        other => panic!("{ctx}: no valid manifest: {other:?}"),
    };
    assert!(
        possible.iter().any(|p| *p == norm(&m)),
        "{ctx}: chosen MANIFEST-{} not among {} possible states\n{m:?}\n{possible:?}",
        m.n,
        possible.len()
    );
    for (k, f) in m.files() {
        assert!(
            vfs.exists(&file_name(f.id, k)).unwrap(),
            "{ctx}: file {} of MANIFEST-{} missing",
            f.id.0,
            m.n
        );
    }
}

/// A crash at every operation of a random sequence (and at its end) recovers at least the last
/// acknowledged state, with its files.
#[test]
fn random_crash_points_keep_acknowledged_installs() {
    let steps = 40;
    for seed in 0..SEEDS {
        let (vfs, possible, total) = run(seed, None, steps);
        for cs in 0..4 {
            check(
                &vfs.sim.crash(cs),
                &possible,
                &format!("seed {seed} end crash {cs}"),
            );
        }
        for k in 0..=total {
            let (vfs, possible, _) = run(seed, Some(k), steps);
            for cs in [k, k + 7777] {
                check(
                    &vfs.sim.crash(cs),
                    &possible,
                    &format!("seed {seed} halt {k} crash {cs}"),
                );
            }
        }
    }
}

/// A checkpointer recovered from a crash image as recovery makes it: the newest valid manifest
/// of the listing, the manifests above it kept.
fn recover(sim: SimVfs) -> (TestVfs, Checkpointer) {
    let vfs = TestVfs {
        sim,
        lists: Arc::default(),
        faults: Arc::default(),
    };
    let names = vfs.sim.list().unwrap();
    let m = match newest_valid_manifest(&vfs.sim, &names).unwrap() {
        Some(AnyManifest::V2(m)) => m,
        None => panic!("no manifest"),
    };
    let kept: Vec<String> = names
        .iter()
        .filter(|n| parse_manifest_name(n).is_some_and(|k| k > m.n))
        .cloned()
        .collect();
    let mut c = Checkpointer::recovered(Arc::new(vfs.clone()), m, &names, None);
    c.set_kept_manifests(kept);
    (vfs, c)
}

/// A crash in a random sequence, recovery, then a crash at every other operation of a second
/// random sequence on the recovered checkpointer: each crash recovers at least the last
/// acknowledged state of its life, with its files.
#[test]
fn crash_recover_crash_keeps_acknowledged_installs() {
    for seed in 0..LIFE_SEEDS {
        let (_, _, total) = run(seed, None, 30);
        for k in (0..=total).step_by(3) {
            let (vfs, possible, _) = run(seed, Some(k), 30);
            let crashed = vfs.sim.crash(k);
            check(&crashed, &possible, &format!("seed {seed} halt {k}"));
            // The second life, from the recovered image.
            let image = crashed.crash(0);
            let (v2, c2) = recover(image.crash(0));
            let start_state = norm(c2.current());
            let s2 = seed * 1000 + k;
            let (_, _, total2) = run_from(c2, v2, s2, None, 20);
            for k2 in (0..=total2).step_by(2) {
                let (v2, c2) = recover(image.crash(1));
                assert_eq!(norm(c2.current()), start_state);
                let (v, mut poss, _) = run_from(c2, v2, s2, Some(k2), 20);
                if poss.is_empty() {
                    poss.push(start_state.clone());
                }
                for cs in [k2, k2 + 31] {
                    check(
                        &v.sim.crash(cs),
                        &poss,
                        &format!("seed {seed} halt {k} life2 halt {k2} crash {cs}"),
                    );
                }
            }
        }
    }
}
