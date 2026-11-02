//! The `Vfs` contract, run on `SimVfs` and on `StdVfs` in a temporary directory (Phase 9 spec,
//! exit criterion 4).

// Helpers outside #[test] functions are not covered by allow-unwrap-in-tests.
#![allow(clippy::unwrap_used)]

use nexdb_core::Error;
use nexdb_log::{SimVfs, Vfs};

/// Behavior every `Vfs` implementation shares, on an empty directory.
fn contract(vfs: &dyn Vfs) {
    assert!(vfs.list().unwrap().is_empty());
    let mut f = vfs.create("a").unwrap();
    assert!(vfs.create("a").is_err(), "create fails on an existing name");
    assert!(f.is_empty().unwrap());
    f.append(b"hello ").unwrap();
    f.append(b"world").unwrap();
    f.sync().unwrap();
    f.append(b"!").unwrap();
    f.sync_data().unwrap();
    vfs.sync_dir().unwrap();
    assert_eq!(f.len().unwrap(), 12);
    assert_eq!(f.read_all().unwrap(), b"hello world!");

    // read_at: in range, short at the end, empty at and past the end, no huge allocation.
    assert_eq!(f.read_at(0, 5).unwrap(), b"hello");
    assert_eq!(f.read_at(6, 5).unwrap(), b"world");
    assert_eq!(f.read_at(6, 100).unwrap(), b"world!");
    assert_eq!(f.read_at(11, 1).unwrap(), b"!");
    assert!(f.read_at(12, 1).unwrap().is_empty());
    assert!(f.read_at(13, 1).unwrap().is_empty());
    assert!(f.read_at(u64::MAX, usize::MAX).unwrap().is_empty());
    assert_eq!(f.read_at(0, usize::MAX).unwrap(), b"hello world!");
    assert!(f.read_at(3, 0).unwrap().is_empty());

    // A second handle sees appends through the first one.
    let g = vfs.open("a").unwrap();
    f.append(b"?").unwrap();
    assert_eq!(g.read_at(12, 8).unwrap(), b"?");
    assert_eq!(g.len().unwrap(), 13);
    drop(g);

    vfs.rename("a", "b").unwrap();
    vfs.sync_dir().unwrap();
    assert_eq!(vfs.list().unwrap(), vec!["b".to_owned()]);
    let mut h = vfs.open("b").unwrap();
    h.append(b"x").unwrap();
    h.sync_data().unwrap();
    assert_eq!(h.read_all().unwrap(), b"hello world!?x");
    vfs.create("c").unwrap();
    vfs.rename("c", "b").unwrap();
    assert_eq!(vfs.list().unwrap(), vec!["b".to_owned()], "rename replaces");
    assert!(vfs.open("b").unwrap().is_empty().unwrap());
    vfs.remove("b").unwrap();
    vfs.sync_dir().unwrap();
    assert!(vfs.list().unwrap().is_empty());
    assert!(matches!(vfs.open("b"), Err(Error::Io { op: "open", .. })));
    assert!(vfs.remove("b").is_err());

    // Random bits: two draws are equal with probability 2^-64.
    assert_ne!(vfs.random_u64(), vfs.random_u64());
}

#[test]
fn sim_vfs_meets_the_contract() {
    contract(&SimVfs::new(1));
}

#[cfg(unix)]
#[test]
fn std_vfs_meets_the_contract() {
    // Test-only cleanup of the temporary directory.
    #[allow(clippy::disallowed_methods)]
    fn remove_dir(dir: &std::path::Path) {
        let _ = std::fs::remove_dir_all(dir);
    }
    let dir = std::env::temp_dir().join(format!("nexdb-vfs-contract-{}", std::process::id()));
    remove_dir(&dir);
    contract(&nexdb_log::StdVfs::new(&dir).unwrap());
    remove_dir(&dir);
}
