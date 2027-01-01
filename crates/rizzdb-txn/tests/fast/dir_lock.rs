//! The directory lock (docs/internals/storage-and-wal.md): `Engine::create` and `Engine::open` take
//! the directory's lock before any other file operation, so a second engine on one directory
//! gets `DatabaseLocked` in the same process or another one, on `StdVfs` and `SimVfs`; the
//! lock file is never deleted.

// Helpers outside #[test] functions are not covered by allow-unwrap-in-tests.
#![allow(clippy::unwrap_used)]
// The harness owns its temporary directories and spawns its own threads (std::fs, scoped
// threads); ADR-0011 constrains engine code.
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Barrier};

use rizzdb_core::{ColumnDef, ColumnId, DataType, Error, Row, TableDefInput, Value};
use rizzdb_log::{LOCK_FILE, SimVfs, StdVfs, Vfs};
use rizzdb_txn::{Engine, EngineConfig};

const CHILD_VAR: &str = "RIZZDB_DIR_LOCK_CHILD";
const CHILD_TEST: &str = "dir_lock::child_process_open_is_locked";

/// A temporary directory removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("rizzdb-dir-lock-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Opens another `Vfs` on a case's directory.
type Another = Box<dyn Fn() -> Arc<dyn Vfs>>;

fn std_vfs(dir: &Path) -> Arc<dyn Vfs> {
    Arc::new(StdVfs::new(dir).unwrap())
}

fn kv() -> TableDefInput {
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("kv"),
        columns: vec![col("k"), col("v")],
        primary_key: vec![ColumnId::ZERO],
    }
}

/// Creates a database with one committed row.
fn populated(vfs: Arc<dyn Vfs>) -> Engine {
    let engine = Engine::create(
        vfs,
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = engine.create_table(kv()).unwrap();
    let mut tx = engine.begin();
    tx.insert(t, Row::new(vec![Value::Int64(1), Value::Int64(2)]))
        .unwrap();
    tx.commit().unwrap();
    engine
}

fn assert_locked<T>(result: rizzdb_core::Result<T>, what: &str) {
    match result {
        Err(Error::DatabaseLocked { .. }) => {}
        Err(e) => panic!("{what}: {e:?}"),
        Ok(_) => panic!("{what}: a second engine on a locked directory"),
    }
}

/// A second `open` or `create` while an engine lives is `DatabaseLocked`, in one process, on
/// both file systems; after the drop, `open` succeeds and sees the data.
#[test]
fn second_open_is_locked() {
    let sim = SimVfs::new(1);
    let dir = TempDir::new("second");
    let cases: [(&str, Arc<dyn Vfs>, Another); 2] = [
        (
            "SimVfs",
            Arc::new(sim.clone()),
            Box::new(move || Arc::new(sim.clone())),
        ),
        ("StdVfs", std_vfs(&dir.0), {
            let path = dir.0.clone();
            Box::new(move || std_vfs(&path))
        }),
    ];
    for (name, vfs, another) in cases {
        let engine = populated(vfs);
        assert_locked(
            Engine::open(
                another(),
                EngineConfig {
                    maintenance: rizzdb_txn::Maintenance::Manual,
                    ..EngineConfig::default()
                },
            ),
            &format!("{name} open"),
        );
        assert_locked(
            Engine::create(
                another(),
                EngineConfig {
                    maintenance: rizzdb_txn::Maintenance::Manual,
                    ..EngineConfig::default()
                },
            ),
            &format!("{name} create"),
        );
        // The refused engines touched nothing: the first one keeps working.
        let mut tx = engine.begin();
        tx.insert(
            rizzdb_core::TableId::ZERO,
            Row::new(vec![Value::Int64(3), Value::Int64(4)]),
        )
        .unwrap();
        tx.commit().unwrap();
        drop(engine);
        let engine = Engine::open(
            another(),
            EngineConfig {
                maintenance: rizzdb_txn::Maintenance::Manual,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        let tx = engine.begin_read_only();
        assert_eq!(
            tx.scan(rizzdb_core::TableId::ZERO).unwrap().len(),
            2,
            "{name}"
        );
        drop(tx);
        drop(engine);
    }
}

/// The child role of [`child_process_open_is_locked`]: opens the directory and reports the
/// outcome on stdout.
fn child(dir: &Path) -> ! {
    let outcome = match Engine::open(
        std_vfs(dir),
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    ) {
        Ok(engine) => {
            drop(engine);
            "opened".to_owned()
        }
        Err(Error::DatabaseLocked { .. }) => "locked".to_owned(),
        Err(e) => format!("error {e:?}"),
    };
    println!("child-outcome: {outcome}");
    #[expect(
        clippy::exit,
        reason = "subprocess lock test exits immediately after reporting outcome"
    )]
    std::process::exit(0);
}

/// Another process (this test binary re-executed) gets `DatabaseLocked` while this process
/// holds the database, and opens it once this process dropped its engine.
#[test]
fn child_process_open_is_locked() {
    if let Ok(dir) = std::env::var(CHILD_VAR) {
        child(Path::new(&dir));
    }
    let dir = TempDir::new("child");
    let run_child = || {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", CHILD_TEST, "--nocapture"])
            .env(CHILD_VAR, &dir.0)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "child failed: {stdout}");
        stdout
            .lines()
            .find_map(|l| l.strip_prefix("child-outcome: "))
            .unwrap_or_else(|| panic!("no outcome: {stdout}"))
            .to_owned()
    };
    let engine = populated(std_vfs(&dir.0));
    assert_eq!(run_child(), "locked");
    drop(engine);
    assert_eq!(run_child(), "opened");
}

/// A crash releases the lock: the crashed file system opens while the engine of the old one
/// still lives (the old one stays locked).
#[test]
fn crash_releases_the_lock() {
    let vfs = SimVfs::new(7);
    let engine = populated(Arc::new(vfs.clone()));
    engine.checkpoint().unwrap();
    let crashed = vfs.crash(7);
    let recovered = Engine::open(
        Arc::new(crashed.clone()),
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    assert_locked(
        Engine::open(
            Arc::new(crashed),
            EngineConfig {
                maintenance: rizzdb_txn::Maintenance::Manual,
                ..EngineConfig::default()
            },
        ),
        "the crashed directory is locked by its new engine",
    );
    assert_locked(
        Engine::open(
            Arc::new(vfs),
            EngineConfig {
                maintenance: rizzdb_txn::Maintenance::Manual,
                ..EngineConfig::default()
            },
        ),
        "the old directory stays locked",
    );
    drop(recovered);
    drop(engine);
}

/// `LOCK` is created by the first engine and survives checkpoints, cleanups, close and reopen;
/// a bootstrap that removes an interrupted bootstrap's leftovers keeps it.
#[test]
fn lock_file_survives_bootstrap_and_cleanup() {
    let dir = TempDir::new("survives");
    // Leftovers of an interrupted bootstrap beside an existing lock file.
    std::fs::write(dir.0.join(LOCK_FILE), b"").unwrap();
    std::fs::write(dir.0.join("00000000000000000001.sys"), b"torn").unwrap();
    let vfs = std_vfs(&dir.0);
    let engine = populated(vfs.clone());
    assert!(vfs.exists(LOCK_FILE).unwrap());
    for k in 10..13 {
        let mut tx = engine.begin();
        tx.insert(
            rizzdb_core::TableId::ZERO,
            Row::new(vec![Value::Int64(k), Value::Int64(0)]),
        )
        .unwrap();
        tx.commit().unwrap();
        engine.checkpoint().unwrap();
    }
    assert!(
        engine.checkpoint_stats().deleted > 0,
        "cleanups deleted files"
    );
    assert!(vfs.exists(LOCK_FILE).unwrap());
    drop(engine);
    assert!(vfs.exists(LOCK_FILE).unwrap(), "not deleted at close");
    let engine = Engine::open(
        vfs.clone(),
        EngineConfig {
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    engine.checkpoint().unwrap();
    drop(engine);
    assert!(vfs.list().unwrap().contains(&LOCK_FILE.to_owned()));
}

/// 200 iterations of 4 threads racing `Engine::open` on one `StdVfs` directory (each through
/// its own `StdVfs`): exactly one wins each time, the others get `DatabaseLocked`.
#[test]
fn slow_open_race_has_one_winner() {
    const ITERATIONS: usize = 200;
    const THREADS: usize = 4;
    let dir = TempDir::new("race");
    drop(populated(std_vfs(&dir.0)));
    for iteration in 0..ITERATIONS {
        let start = Barrier::new(THREADS);
        let tried = Barrier::new(THREADS);
        let outcomes: Vec<bool> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..THREADS)
                .map(|_| {
                    scope.spawn(|| {
                        let vfs = std_vfs(&dir.0);
                        start.wait();
                        let result = Engine::open(
                            vfs,
                            EngineConfig {
                                maintenance: rizzdb_txn::Maintenance::Manual,
                                ..EngineConfig::default()
                            },
                        );
                        // Every thread has tried before the winner drops its engine.
                        tried.wait();
                        match result {
                            Ok(engine) => {
                                drop(engine);
                                true
                            }
                            Err(Error::DatabaseLocked { .. }) => false,
                            Err(e) => panic!("iteration {iteration}: {e:?}"),
                        }
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(
            outcomes.iter().filter(|won| **won).count(),
            1,
            "iteration {iteration}: {outcomes:?}"
        );
    }
}

/// `create` refuses a directory that holds an entry no engine makes, with `DirectoryNotEmpty`
/// naming it and nothing removed: a sub-directory, a symbolic link (also one to a file with
/// an engine's name), beside an interrupted create's lock file. Once they are gone, `create`
/// succeeds.
#[test]
fn create_refuses_a_directory_holding_a_sub_directory_or_a_link() {
    let dir = TempDir::new("foreign-entries");
    let outside = TempDir::new("foreign-target");
    std::fs::write(outside.0.join("MANIFEST-1"), b"not a manifest").unwrap();
    type Make<'a> = Box<dyn Fn(&Path) + 'a>;
    let cases: [(&str, Make<'_>); 3] = [
        ("attic", Box::new(|p| std::fs::create_dir(p).unwrap())),
        (
            "link",
            Box::new(|p| std::os::unix::fs::symlink(&outside.0, p).unwrap()),
        ),
        (
            "MANIFEST-1",
            Box::new(|p| std::os::unix::fs::symlink(outside.0.join("MANIFEST-1"), p).unwrap()),
        ),
    ];
    for (name, make) in &cases {
        let entry = dir.0.join(name);
        make(&entry);
        match Engine::create(std_vfs(&dir.0), EngineConfig::default()) {
            Err(Error::DirectoryNotEmpty { name: found }) => assert_eq!(found, *name),
            Err(e) => panic!("{name}: expected DirectoryNotEmpty, got {e:?}"),
            Ok(_) => panic!("{name}: created beside a foreign entry"),
        }
        assert!(entry.symlink_metadata().is_ok(), "{name} stays");
        if entry.is_dir() && !entry.is_symlink() {
            std::fs::remove_dir(&entry).unwrap();
        } else {
            std::fs::remove_file(&entry).unwrap();
        }
    }
    let engine = Engine::create(std_vfs(&dir.0), EngineConfig::default()).unwrap();
    engine.create_table(kv()).unwrap();
}
