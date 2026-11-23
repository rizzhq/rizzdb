//! The `Vfs` contract, run on `SimVfs` and on `StdVfs` in a temporary directory (Phase 9 spec,
//! exit criterion 4).

// Helpers outside #[test] functions are not covered by allow-unwrap-in-tests.
#![allow(clippy::unwrap_used)]

use nexdb_core::Error;
use nexdb_log::{ExportMode, Exported, SimVfs, Vfs};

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

    read_handles(vfs);

    // Random bits: two draws are equal with probability 2^-64.
    assert_ne!(vfs.random_u64(), vfs.random_u64());
}

/// `open_read` (Phase 13b): a shared read-only handle with `read_at`'s rules, usable from
/// several threads at once, independent of other handles; missing names fail like `open`.
fn read_handles(vfs: &dyn Vfs) {
    assert!(matches!(
        vfs.open_read("r"),
        Err(Error::Io {
            op: "open_read",
            ..
        })
    ));
    let mut w = vfs.create("r").unwrap();
    let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
    w.append(&data).unwrap();
    w.sync().unwrap();
    vfs.sync_dir().unwrap();
    let r = vfs.open_read("r").unwrap();
    assert_eq!(r.len().unwrap(), 10_000);
    assert!(!r.is_empty().unwrap());
    assert_eq!(r.read_at(0, 10).unwrap(), &data[..10]);
    assert_eq!(r.read_at(9_990, 100).unwrap(), &data[9_990..]);
    assert!(r.read_at(10_000, 1).unwrap().is_empty());
    assert!(r.read_at(u64::MAX, usize::MAX).unwrap().is_empty());
    assert_eq!(r.read_at(0, usize::MAX).unwrap(), data);
    // read_into (Phase 21 item 6): the bytes read straight into the caller's buffer, short at
    // the end, nothing at or past it; bytes past the count stay untouched.
    let mut buf = vec![0xEEu8; 300];
    assert_eq!(r.read_into(100, &mut buf).unwrap(), 300);
    assert_eq!(buf, &data[100..400]);
    let mut buf = vec![0xEEu8; 300];
    assert_eq!(r.read_into(9_900, &mut buf).unwrap(), 100);
    assert_eq!(&buf[..100], &data[9_900..]);
    assert!(buf[100..].iter().all(|b| *b == 0xEE));
    assert_eq!(r.read_into(10_000, &mut buf).unwrap(), 0);
    assert_eq!(r.read_into(u64::MAX, &mut buf).unwrap(), 0);
    assert_eq!(r.read_into(0, &mut []).unwrap(), 0);
    drop(w);
    // Shared by reference across threads (`Sync`): every thread reads its own ranges.
    let second = vfs.open_read("r").unwrap();
    // Test-only threads: the contract is that one handle serves concurrent readers.
    #[allow(clippy::disallowed_methods)]
    std::thread::scope(|s| {
        for t in 0..4u64 {
            let (r, second, data) = (&r, &second, &data);
            s.spawn(move || {
                for k in 0..50u64 {
                    let at = (t * 997 + k * 131) % 10_000;
                    let want = &data[at as usize..(at as usize + 64).min(10_000)];
                    assert_eq!(r.read_at(at, 64).unwrap(), want);
                    assert_eq!(second.read_at(at, 64).unwrap(), want);
                }
            });
        }
    });
    drop((r, second));
    vfs.remove("r").unwrap();
    vfs.sync_dir().unwrap();
}

/// `Vfs::export` (Phase 26 exit 7, ADR 0038 decision 3) from `src` into the empty `dest`: the
/// first `len` bytes arrive as a new file, also across several copy chunks, in either mode
/// (copy only since cut-list item 1: always `Copied`); a prefix, an empty export; a missing
/// source, one shorter than `len` (which creates nothing) and an existing destination name
/// fail; the source is unchanged.
fn export_contract(src: &dyn Vfs, dest: &dyn Vfs) {
    let data: Vec<u8> = (0..2_500_000u32).map(|i| (i % 253) as u8).collect();
    let mut f = src.create("e.run").unwrap();
    f.append(&data).unwrap();
    f.sync().unwrap();
    src.sync_dir().unwrap();
    let len = data.len() as u64;
    for (to, mode) in [
        ("whole", ExportMode::LinkOrCopy),
        ("copy", ExportMode::Copy),
    ] {
        let done = src.export("e.run", len, dest, to, mode).unwrap();
        assert_eq!(done, Exported::Copied { bytes: len }, "{mode:?}");
        assert_eq!(dest.open(to).unwrap().read_all().unwrap(), data, "{mode:?}");
    }
    let done = src.export("e.run", 1_000, dest, "prefix", ExportMode::default());
    assert_eq!(done.unwrap(), Exported::Copied { bytes: 1_000 });
    assert_eq!(
        dest.open("prefix").unwrap().read_all().unwrap(),
        &data[..1_000]
    );
    src.export("e.run", 0, dest, "empty", ExportMode::default())
        .unwrap();
    assert!(dest.open("empty").unwrap().is_empty().unwrap());
    assert!(matches!(
        src.export("missing", 1, dest, "m", ExportMode::default()),
        Err(Error::Io { .. })
    ));
    assert!(matches!(
        src.export("e.run", len + 1, dest, "long", ExportMode::default()),
        Err(Error::Io { .. })
    ));
    assert!(
        !dest.exists("long").unwrap(),
        "nothing created for a short source"
    );
    assert!(
        src.export("e.run", 10, dest, "whole", ExportMode::default())
            .is_err(),
        "an existing destination name"
    );
    dest.sync_dir().unwrap();
    assert_eq!(
        dest.list().unwrap(),
        ["copy", "empty", "prefix", "whole"].map(str::to_owned)
    );
    assert_eq!(
        src.open("e.run").unwrap().read_all().unwrap(),
        data,
        "unchanged"
    );
    src.remove("e.run").unwrap();
    src.sync_dir().unwrap();
}

#[test]
fn sim_vfs_meets_the_contract() {
    contract(&SimVfs::new(1));
    let (src, dest) = (SimVfs::new(4), SimVfs::new(5));
    export_contract(&src, &dest);
    assert_eq!(src.local_dir(), None);
}

/// `SimVfs::export` copies the source's **durable** bytes only (exporting unsynced bytes is a
/// caller bug): fewer durable bytes than `len` fail before the destination is created. The
/// copy's bytes are durable at once, its directory entry only after `dest.sync_dir()`: a crash
/// before it may lose the entry (never the bytes of a kept entry), a crash after it keeps the
/// whole copy. The export is one operation of the source (halts).
#[test]
fn sim_export_requires_durable_bytes() {
    let src = SimVfs::new(6);
    let mut f = src.create("f").unwrap();
    f.append(&[7u8; 100]).unwrap();
    f.sync().unwrap();
    f.append(&[8u8; 50]).unwrap();
    src.sync_dir().unwrap();
    let dest = SimVfs::new(7);
    let r = src.export("f", 150, &dest, "g", ExportMode::default());
    assert!(matches!(r, Err(Error::Io { op: "export", .. })), "{r:?}");
    assert!(!dest.exists("g").unwrap());
    let before = src.ops();
    src.export("f", 100, &dest, "g", ExportMode::default())
        .unwrap();
    assert_eq!(src.ops(), before + 1, "one operation of the source");
    // Before `dest.sync_dir()`: some crash loses the entry; a kept one has every byte.
    let mut lost = 0;
    for seed in 0..32 {
        let crashed = dest.crash(seed);
        match crashed.open("g") {
            Ok(g) => assert_eq!(g.read_all().unwrap(), vec![7u8; 100], "seed {seed}"),
            Err(_) => lost += 1,
        }
    }
    assert!(
        lost > 0,
        "the directory entry is pending until dest.sync_dir()"
    );
    dest.sync_dir().unwrap();
    for seed in 0..32 {
        let crashed = dest.crash(seed);
        assert_eq!(
            crashed.open("g").unwrap().read_all().unwrap(),
            vec![7u8; 100]
        );
    }
    // Halted: the export fails before it touches `dest`.
    src.halt_after(0);
    assert!(
        src.export("f", 100, &dest, "h", ExportMode::default())
            .is_err()
    );
    assert!(!dest.exists("h").unwrap());
}

/// `SimVfs` read handles count as operations (halts) and keep their file object alive after
/// the name is removed, like any open handle (its rule 7).
#[test]
fn sim_vfs_read_handles_are_operations_and_keep_the_file() {
    let vfs = SimVfs::new(3);
    let mut w = vfs.create("f").unwrap();
    w.append(b"abc").unwrap();
    drop(w);
    let before = vfs.ops();
    let r = vfs.open_read("f").unwrap();
    assert_eq!(vfs.ops(), before + 1);
    vfs.remove("f").unwrap();
    vfs.sync_dir().unwrap();
    assert_eq!(r.read_at(0, 3).unwrap(), b"abc");
    let objects = vfs.file_objects();
    drop(r);
    assert_eq!(
        vfs.file_objects(),
        objects - 1,
        "freed with the last handle"
    );
    vfs.halt_after(vfs.ops());
    assert!(vfs.open_read("f").is_err());
}

/// The default `open_read` (a locked `open` handle) meets the same read contract.
#[test]
fn default_read_handles_meet_the_contract() {
    struct Plain(SimVfs);
    impl Vfs for Plain {
        fn create(&self, name: &str) -> nexdb_core::Result<Box<dyn nexdb_log::VfsFile>> {
            self.0.create(name)
        }
        fn open(&self, name: &str) -> nexdb_core::Result<Box<dyn nexdb_log::VfsFile>> {
            self.0.open(name).map_err(|e| match e {
                Error::Io { file, message, .. } => Error::Io {
                    op: "open_read",
                    file,
                    message,
                },
                e => e,
            })
        }
        fn list(&self) -> nexdb_core::Result<Vec<String>> {
            self.0.list()
        }
        fn rename(&self, from: &str, to: &str) -> nexdb_core::Result<()> {
            self.0.rename(from, to)
        }
        fn remove(&self, name: &str) -> nexdb_core::Result<()> {
            self.0.remove(name)
        }
        fn sync_dir(&self) -> nexdb_core::Result<()> {
            self.0.sync_dir()
        }
        fn random_u64(&self) -> u64 {
            self.0.random_u64()
        }
        fn lock(&self) -> nexdb_core::Result<Box<dyn nexdb_log::VfsLock>> {
            self.0.lock()
        }
        fn exists(&self, name: &str) -> nexdb_core::Result<bool> {
            self.0.exists(name)
        }
        fn export(
            &self,
            name: &str,
            len: u64,
            dest: &dyn nexdb_log::Vfs,
            to: &str,
            mode: nexdb_log::ExportMode,
        ) -> nexdb_core::Result<nexdb_log::Exported> {
            self.0.export(name, len, dest, to, mode)
        }
        fn local_dir(&self) -> Option<&std::path::Path> {
            self.0.local_dir()
        }
    }
    read_handles(&Plain(SimVfs::new(2)));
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

/// `StdVfs::export` (Phase 26 exit 7) into another directory: the shared contract, then a copy
/// in every mode, never a link (cut-list item 1, spec note 26): the source keeps one link and
/// the destination is another inode. `local_dir` names the directory.
#[cfg(unix)]
#[test]
fn std_vfs_export_copies() {
    // Test-only inspection and cleanup of the temporary directories.
    #[allow(clippy::disallowed_methods)]
    fn remove_dir(dir: &std::path::Path) {
        let _ = std::fs::remove_dir_all(dir);
    }
    #[allow(clippy::disallowed_methods)]
    fn inode(path: &std::path::Path) -> (u64, u64) {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(path).unwrap();
        (m.ino(), m.nlink())
    }
    let base = std::env::temp_dir().join(format!("nexdb-vfs-export-{}", std::process::id()));
    remove_dir(&base);
    let (a, b) = (base.join("src"), base.join("dest"));
    let src = nexdb_log::StdVfs::new(&a).unwrap();
    let dest = nexdb_log::StdVfs::new(&b).unwrap();
    assert_eq!(src.local_dir(), Some(a.as_path()));
    export_contract(&src, &dest);
    let mut f = src.create("r.run").unwrap();
    f.append(b"immutable").unwrap();
    f.sync().unwrap();
    src.sync_dir().unwrap();
    let done = src.export("r.run", 9, &dest, "r.run", ExportMode::LinkOrCopy);
    assert_eq!(done.unwrap(), Exported::Copied { bytes: 9 });
    dest.sync_dir().unwrap();
    let (source, copy) = (inode(&a.join("r.run")), inode(&b.join("r.run")));
    assert_eq!(source.1, 1, "the source has no second link");
    assert_ne!(source.0, copy.0, "the destination is another file");
    assert_eq!(
        dest.open("r.run").unwrap().read_all().unwrap(),
        b"immutable"
    );
    remove_dir(&base);
}
