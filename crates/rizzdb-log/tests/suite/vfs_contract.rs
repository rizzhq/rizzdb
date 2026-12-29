//! The `Vfs` contract, run on `SimVfs` and on `StdVfs` in a temporary directory.

// Helpers outside #[test] functions are not covered by allow-unwrap-in-tests.
#![allow(clippy::unwrap_used)]

use rizzdb_core::Error;
use rizzdb_log::{SimVfs, Vfs};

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
    assert!(matches!(
        vfs.open_read("b"),
        Err(Error::Io {
            op: "open_read",
            ..
        })
    ));
    assert!(matches!(
        vfs.rename("b", "d"),
        Err(Error::Io { op: "rename", .. })
    ));
    assert!(matches!(
        vfs.remove("b"),
        Err(Error::Io { op: "remove", .. })
    ));

    // Preallocated handle isolation: creator writes sequentially from offset 0 without growing
    // length until past preallocated size, while a second opened handle appends at EOF without
    // clobbering the creator's write cursor.
    let mut pre1 = vfs.create_preallocated("pre", 16).unwrap();
    assert_eq!(pre1.len().unwrap(), 16);
    assert!(
        vfs.create_preallocated("pre", 16).is_err(),
        "create_preallocated fails on existing name"
    );
    pre1.append(b"abcd").unwrap();
    assert_eq!(pre1.len().unwrap(), 16);
    let mut pre2 = vfs.open("pre").unwrap();
    pre2.append(b"XY").unwrap();
    assert_eq!(pre2.len().unwrap(), 18);
    pre1.append(b"efgh").unwrap();
    let mut expected_pre = b"abcdefgh\0\0\0\0\0\0\0\0XY".to_vec();
    assert_eq!(pre1.read_all().unwrap(), expected_pre);
    expected_pre.clear();
    drop((pre1, pre2));
    vfs.remove("pre").unwrap();

    // Open handles survive `remove` and replacing `rename` (POSIX unlink semantics).
    let mut u1 = vfs.create("u1").unwrap();
    u1.append(b"alive-after-remove").unwrap();
    let r1 = vfs.open_read("u1").unwrap();
    drop(u1);
    vfs.remove("u1").unwrap();
    assert!(!vfs.exists("u1").unwrap());
    assert_eq!(r1.len().unwrap(), 18);
    assert_eq!(r1.read_all().unwrap(), b"alive-after-remove");
    drop(r1);

    let mut u2 = vfs.create("u2").unwrap();
    u2.append(b"old-target").unwrap();
    let r2 = vfs.open_read("u2").unwrap();
    drop(u2);
    let mut u3 = vfs.create("u3").unwrap();
    u3.append(b"new-target").unwrap();
    drop(u3);
    vfs.rename("u3", "u2").unwrap();
    assert_eq!(r2.read_all().unwrap(), b"old-target");
    assert_eq!(
        vfs.open_read("u2").unwrap().read_all().unwrap(),
        b"new-target"
    );
    drop(r2);
    vfs.remove("u2").unwrap();

    // `read_many`, `read_many_files`, and `will_need` parity.
    let mut m1 = vfs.create("m1").unwrap();
    m1.append(b"0123456789").unwrap();
    let mut m2 = vfs.create("m2").unwrap();
    m2.append(b"abcdefghij").unwrap();
    let mr1: std::sync::Arc<dyn rizzdb_log::VfsReadFile> =
        std::sync::Arc::from(vfs.open_read("m1").unwrap());
    let mr2: std::sync::Arc<dyn rizzdb_log::VfsReadFile> =
        std::sync::Arc::from(vfs.open_read("m2").unwrap());
    mr1.will_need(0, 10);
    assert!(mr1.read_many(&[]).unwrap().is_empty());
    assert_eq!(
        mr1.read_many(&[(2, 3), (7, 10)]).unwrap(),
        vec![b"234".to_vec(), b"789".to_vec()]
    );
    assert!(mr1.read_many_files(&[]).unwrap().is_empty());
    assert_eq!(
        mr1.read_many_files(&[(mr1.clone(), 0, 4), (mr2.clone(), 5, 5)])
            .unwrap(),
        vec![b"0123".to_vec(), b"fghij".to_vec()]
    );
    drop((m1, m2, mr1, mr2));
    vfs.remove("m1").unwrap();
    vfs.remove("m2").unwrap();

    read_handles(vfs);
    io_batch_contract(vfs);

    // Random bits: two draws are equal with probability 2^-64.
    assert_ne!(vfs.random_u64(), vfs.random_u64());
}

/// `open_read`: a shared read-only handle with `read_at`'s rules, usable from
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
    let r = vfs.open_read("r").unwrap();
    assert_eq!(r.len().unwrap(), 10_000);
    assert!(!r.is_empty().unwrap());
    assert_eq!(r.read_at(0, 10).unwrap(), &data[..10]);
    assert_eq!(r.read_at(9_990, 100).unwrap(), &data[9_990..]);
    assert!(r.read_at(10_000, 1).unwrap().is_empty());
    assert!(r.read_at(u64::MAX, usize::MAX).unwrap().is_empty());
    assert_eq!(r.read_at(0, usize::MAX).unwrap(), data);
    // `read_into`: the bytes read straight into the caller's buffer, short at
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
}

/// `Vfs::export` (ADR-0038 decision 3) from `src` into the empty `dest`: the
/// first `len` bytes arrive as a new file, also across several copy chunks, twice, and the
/// export returns `len`; a prefix, an empty export; a missing
/// source, one shorter than `len` (which creates nothing) and an existing destination name
/// fail; the source is unchanged.
fn export_contract(src: &dyn Vfs, dest: &dyn Vfs, size: usize) {
    let data: Vec<u8> = (0..size).map(|i| (i % 253) as u8).collect();
    let mut f = src.create("e.run").unwrap();
    f.append(&data).unwrap();
    f.sync().unwrap();
    src.sync_dir().unwrap();
    let len = data.len() as u64;
    for to in ["whole", "copy"] {
        let done = src.export("e.run", len, dest, to).unwrap();
        assert_eq!(done, len, "{to}");
        assert_eq!(dest.open(to).unwrap().read_all().unwrap(), data, "{to}");
    }
    let done = src.export("e.run", 1_000, dest, "prefix");
    assert_eq!(done.unwrap(), 1_000);
    assert_eq!(
        dest.open("prefix").unwrap().read_all().unwrap(),
        &data[..1_000]
    );
    src.export("e.run", 0, dest, "empty").unwrap();
    assert!(dest.open("empty").unwrap().is_empty().unwrap());
    assert!(matches!(
        src.export("missing", 1, dest, "m"),
        Err(Error::Io { .. })
    ));
    assert!(matches!(
        src.export("e.run", len + 1, dest, "long"),
        Err(Error::Io { .. })
    ));
    assert!(
        !dest.exists("long").unwrap(),
        "nothing created for a short source"
    );
    assert!(
        src.export("e.run", 10, dest, "whole").is_err(),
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
    export_contract(&src, &dest, 2_500_000);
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
    let r = src.export("f", 150, &dest, "g");
    assert!(matches!(r, Err(Error::Io { op: "export", .. })), "{r:?}");
    assert!(!dest.exists("g").unwrap());
    let before = src.ops();
    src.export("f", 100, &dest, "g").unwrap();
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
    assert!(src.export("f", 100, &dest, "h").is_err());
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
        fn create(&self, name: &str) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsFile>> {
            self.0.create(name)
        }
        fn open(&self, name: &str) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsFile>> {
            self.0.open(name).map_err(|e| match e {
                Error::Io { file, message, .. } => Error::Io {
                    op: "open_read",
                    file,
                    message,
                },
                e => e,
            })
        }
        fn list(&self) -> rizzdb_core::Result<Vec<String>> {
            self.0.list()
        }
        fn rename(&self, from: &str, to: &str) -> rizzdb_core::Result<()> {
            self.0.rename(from, to)
        }
        fn remove(&self, name: &str) -> rizzdb_core::Result<()> {
            self.0.remove(name)
        }
        fn sync_dir(&self) -> rizzdb_core::Result<()> {
            self.0.sync_dir()
        }
        fn random_u64(&self) -> u64 {
            self.0.random_u64()
        }
        fn lock(&self) -> rizzdb_core::Result<Box<dyn rizzdb_log::VfsLock>> {
            self.0.lock()
        }
        fn exists(&self, name: &str) -> rizzdb_core::Result<bool> {
            self.0.exists(name)
        }
        fn export(
            &self,
            name: &str,
            len: u64,
            dest: &dyn rizzdb_log::Vfs,
            to: &str,
        ) -> rizzdb_core::Result<u64> {
            self.0.export(name, len, dest, to)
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
    let dir = std::env::temp_dir().join(format!("rizzdb-vfs-contract-{}", std::process::id()));
    remove_dir(&dir);
    contract(&rizzdb_log::StdVfs::new(&dir).unwrap());
    remove_dir(&dir);
}

/// `StdVfs::export` into another directory: the shared contract, then a copy (never a link):
/// the source keeps one link and the destination
/// is another inode.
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
    let base = std::env::temp_dir().join(format!("rizzdb-vfs-export-{}", std::process::id()));
    remove_dir(&base);
    let (a, b) = (base.join("src"), base.join("dest"));
    let src = rizzdb_log::StdVfs::new(&a).unwrap();
    let dest = rizzdb_log::StdVfs::new(&b).unwrap();
    // 1 MiB + 4 KiB still crosses the 1 MiB EXPORT_CHUNK boundary while avoiding multi-megabyte
    // ext4 fsync spikes in the parallel fast tier.
    export_contract(&src, &dest, (1 << 20) + 4096);
    let mut f = src.create("r.run").unwrap();
    f.append(b"immutable").unwrap();
    f.sync().unwrap();
    src.sync_dir().unwrap();
    let done = src.export("r.run", 9, &dest, "r.run");
    assert_eq!(done.unwrap(), 9);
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

#[test]
fn read_only_overlay_vfs_meets_the_contract() {
    let base = std::sync::Arc::new(SimVfs::new(7));
    let mem = rizzdb_core::MemoryManager::unlimited();
    let overlay = rizzdb_log::ReadOnlyOverlayVfs::new(
        base.clone(),
        mem.clone(),
        rizzdb_core::MemoryClass::Cache,
    );
    contract(&overlay);

    // Pre-populated base: overlay reads base without mutating it, and normalizes missing error ops.
    let mut f = base.create("base.dat").unwrap();
    f.append(b"base-payload").unwrap();
    f.sync().unwrap();
    drop(f);
    let overlay2 =
        rizzdb_log::ReadOnlyOverlayVfs::new(base.clone(), mem, rizzdb_core::MemoryClass::Cache);
    assert_eq!(
        overlay2.open_read("base.dat").unwrap().read_all().unwrap(),
        b"base-payload"
    );
    assert!(matches!(
        overlay2.open("no-such-base"),
        Err(Error::Io { op: "open", .. })
    ));
    assert!(matches!(
        overlay2.rename("no-such-base", "dst"),
        Err(Error::Io { op: "rename", .. })
    ));
    overlay2.remove("base.dat").unwrap();
    assert!(!overlay2.exists("base.dat").unwrap());
    assert!(
        base.exists("base.dat").unwrap(),
        "ReadOnlyOverlayVfs must never mutate base"
    );
}

#[test]
fn loom_vfs_meets_the_contract() {
    let vfs = rizzdb_log::testing::LoomVfs::new();
    contract(&vfs);
}

/// Shared `IoBatch` contract run across every enrolled [`Vfs`] implementation (`ADR-0123`).
fn io_batch_contract(vfs: &dyn Vfs) {
    use rizzdb_core::{DEFAULT_SLAB_BYTES, MemoryArbitrator, WorkSlab};
    use rizzdb_log::{IoReadSlot, execute_sequential_batch, read_batch_into_slabs};
    use std::ops::ControlFlow;

    let files_data: Vec<Vec<u8>> = (0..4usize)
        .map(|f| {
            let len = 48 * 1024 + f * 1_337;
            (0..len)
                .map(|i| ((f * 31 + i * 7 + (i >> 8)) % 251) as u8 | 1)
                .collect()
        })
        .collect();
    let names = ["b0.run", "b1.run", "b2.run", "b3.run"];
    for (name, data) in names.iter().zip(&files_data) {
        let mut wf = vfs.create(name).unwrap();
        wf.append(data).unwrap();
        wf.sync().unwrap();
    }
    vfs.sync_dir().unwrap();

    let readers: Vec<Box<dyn rizzdb_log::VfsReadFile>> =
        names.iter().map(|n| vfs.open_read(n).unwrap()).collect();

    // 1. Empty batch.
    let empty_summary = readers[0]
        .read_batch_unordered(&mut [], &mut |_, _| ControlFlow::Continue(()))
        .unwrap();
    assert_eq!(empty_summary.completed, 0);
    assert_eq!(empty_summary.cancelled, 0);

    // 2. Multi-file > SQ-depth batch (160 ops > RING_ENTRIES=128) covering aligned, unaligned,
    //    >= 32 KiB async-threshold spans, short-at-EOF, past-EOF, u64::MAX offset, and 0-len.
    let mut specs: Vec<(usize, u64, usize)> = Vec::new();
    for i in 0..150usize {
        let f = i % readers.len();
        let len = match i % 5 {
            0 => 3_777,
            1 => 8 * 1024,
            2 => 16 * 1024,
            3 => 36 * 1024,
            _ => 512,
        };
        let max_off = files_data[f].len().saturating_sub(len / 2).max(1);
        let off = ((i * 4_099 + f * 97) % max_off) as u64;
        specs.push((f, off, len));
    }
    // Edge cases: exact EOF, past EOF, u64::MAX offset, i64::MAX-10 crossing i64::MAX, 0-len, short tail.
    specs.push((0, files_data[0].len() as u64, 128));
    specs.push((1, files_data[1].len() as u64 + 4096, 256));
    specs.push((2, u64::MAX, 64));
    specs.push((2, (i64::MAX as u64) - 10, 100));
    specs.push((3, 17, 0));
    specs.push((0, files_data[0].len() as u64 - 19, 128));

    // Reference outputs via sequential fallback.
    let mut ref_bufs: Vec<Vec<u8>> = specs.iter().map(|&(_, _, len)| vec![0xAA; len]).collect();
    let mut ref_out: Vec<Option<Vec<u8>>> = vec![None; specs.len()];
    {
        let mut ref_slots: Vec<IoReadSlot<'_>> = specs
            .iter()
            .zip(ref_bufs.iter_mut())
            .map(|(&(f, off, _), buf)| IoReadSlot::new(&*readers[f], off, buf.as_mut_slice()))
            .collect();
        let ref_sum = execute_sequential_batch(&mut ref_slots, &mut |idx, res| {
            ref_out[idx] = Some(res.unwrap().to_vec());
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(ref_sum.completed, specs.len());
    }

    // Direct `read_batch_unordered` parity against sequential reference.
    let mut batch_bufs: Vec<Vec<u8>> = specs.iter().map(|&(_, _, len)| vec![0x55; len]).collect();
    let mut batch_out: Vec<Option<Vec<u8>>> = vec![None; specs.len()];
    {
        let mut slots: Vec<IoReadSlot<'_>> = specs
            .iter()
            .zip(batch_bufs.iter_mut())
            .map(|(&(f, off, _), buf)| IoReadSlot::new(&*readers[f], off, buf.as_mut_slice()))
            .collect();
        let sum = readers[0]
            .read_batch_unordered(&mut slots, &mut |idx, res| {
                assert!(
                    batch_out[idx].is_none(),
                    "duplicate completion for op {idx}"
                );
                batch_out[idx] = Some(res.unwrap().to_vec());
                ControlFlow::Continue(())
            })
            .unwrap();
        assert_eq!(sum.completed, specs.len());
        assert_eq!(sum.cancelled, 0);
    }
    assert_eq!(batch_out, ref_out);

    // 3. `read_batch_into_slabs` over WorkSlabs (including oversized span > slab_bytes fallback,
    //    empty-slabs fallback, and multi-wave chunking).
    let arb = MemoryArbitrator::with_release_delay(4 << 20, DEFAULT_SLAB_BYTES, 1 << 20, 0);
    let mut slabs: Vec<WorkSlab> = (0..4).map(|_| arb.try_claim_work_slab().unwrap()).collect();
    let slab_reqs: Vec<(&dyn rizzdb_log::VfsReadFile, u64, usize)> = specs
        .iter()
        .map(|&(f, off, len)| (&*readers[f] as &dyn rizzdb_log::VfsReadFile, off, len))
        .collect();
    let mut slab_out: Vec<Option<Vec<u8>>> = vec![None; specs.len()];
    let slab_sum = read_batch_into_slabs(&slab_reqs, &mut slabs, |idx, res| {
        assert!(slab_out[idx].is_none(), "duplicate slab completion {idx}");
        slab_out[idx] = Some(res.unwrap().to_vec());
        ControlFlow::Continue(())
    })
    .unwrap();
    assert_eq!(slab_sum.completed, specs.len());
    assert_eq!(slab_sum.cancelled, 0);
    assert_eq!(slab_out, ref_out);

    // Oversized span (> slab_bytes) + empty-slabs fallback parity.
    let small_arb = MemoryArbitrator::with_release_delay(1 << 20, 4096, 256 << 10, 0);
    let mut small_slabs = vec![small_arb.try_claim_work_slab().unwrap()];
    let mut small_out: Vec<Option<Vec<u8>>> = vec![None; 6];
    let small_sum = read_batch_into_slabs(&slab_reqs[..6], &mut small_slabs, |idx, res| {
        small_out[idx] = Some(res.unwrap().to_vec());
        ControlFlow::Continue(())
    })
    .unwrap();
    assert_eq!(small_sum.completed, 6);
    assert_eq!(&small_out[..], &ref_out[..6]);
    drop(small_slabs);
    assert_eq!(small_arb.snapshot().work_slab_bytes, 0);

    let mut empty_out: Vec<Option<Vec<u8>>> = vec![None; 3];
    let empty_slab_sum = read_batch_into_slabs(&slab_reqs[..3], &mut [], |idx, res| {
        empty_out[idx] = Some(res.unwrap().to_vec());
        ControlFlow::Continue(())
    })
    .unwrap();
    assert_eq!(empty_slab_sum.completed, 3);
    assert_eq!(&empty_out[..], &ref_out[..3]);

    // 4. Early `ControlFlow::Break(())` mid-batch cancel-and-drain + canary check.
    let mut delivered = 0usize;
    let cancel_sum = read_batch_into_slabs(&slab_reqs[..64], &mut slabs, |idx, res| {
        let got = res.unwrap();
        assert_eq!(got, ref_out[idx].as_deref().unwrap());
        delivered += 1;
        if delivered >= 3 {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .unwrap();
    assert_eq!(cancel_sum.completed, 3);
    assert_eq!(cancel_sum.completed + cancel_sum.cancelled, 64);
    for s in &mut slabs {
        s.as_mut_slice().fill(0xCC);
        assert!(s.as_slice().iter().all(|&b| b == 0xCC));
    }
    drop(slabs);
    assert_eq!(arb.snapshot().work_slab_bytes, 0);

    drop(readers);
    for name in names {
        vfs.remove(name).unwrap();
    }
}

#[test]
fn sim_vfs_io_batch_faults_reorder_short_read_retry_and_cancel() {
    use rizzdb_core::{DEFAULT_SLAB_BYTES, MemoryArbitrator, WorkSlab};
    use rizzdb_log::{SimBatchFaults, read_batch_into_slabs};
    use std::ops::ControlFlow;

    let build_and_run = |seed: u64| {
        let vfs = SimVfs::new(seed);
        let payload_a: Vec<u8> = (0..32_768usize)
            .map(|i| ((i * 13) % 251) as u8 | 1)
            .collect();
        let payload_b: Vec<u8> = (0..24_576usize)
            .map(|i| ((i * 29 + 7) % 251) as u8 | 1)
            .collect();
        let mut fa = vfs.create("a.run").unwrap();
        fa.append(&payload_a).unwrap();
        fa.sync().unwrap();
        let mut fb = vfs.create("b.run").unwrap();
        fb.append(&payload_b).unwrap();
        fb.sync().unwrap();
        vfs.sync_dir().unwrap();
        drop((fa, fb));

        vfs.set_batch_faults(SimBatchFaults {
            reorder: true,
            short_read_prob: 0.75,
            retry_prob: 0.50,
        });

        let ra = vfs.open_read("a.run").unwrap();
        let rb = vfs.open_read("b.run").unwrap();
        let reqs: Vec<(&dyn rizzdb_log::VfsReadFile, u64, usize)> = (0..32usize)
            .map(|i| {
                if i % 2 == 0 {
                    (
                        &*ra as &dyn rizzdb_log::VfsReadFile,
                        (i * 512) as u64,
                        2_048,
                    )
                } else {
                    (
                        &*rb as &dyn rizzdb_log::VfsReadFile,
                        (i * 384) as u64,
                        1_536,
                    )
                }
            })
            .collect();

        let arb = MemoryArbitrator::with_release_delay(4 << 20, DEFAULT_SLAB_BYTES, 1 << 20, 0);
        let mut slabs: Vec<WorkSlab> = (0..2).map(|_| arb.try_claim_work_slab().unwrap()).collect();

        let mut order = Vec::with_capacity(reqs.len());
        let mut outputs: Vec<Option<Vec<u8>>> = vec![None; reqs.len()];
        let sum = read_batch_into_slabs(&reqs, &mut slabs, |idx, res| {
            order.push(idx);
            outputs[idx] = Some(res.unwrap().to_vec());
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(sum.completed, reqs.len());
        assert_eq!(sum.cancelled, 0);
        assert!(
            sum.short_read_resubmits > 0,
            "expected simulated short reads"
        );
        assert!(
            sum.transient_retries > 0,
            "expected simulated transient retries"
        );
        assert_ne!(
            order,
            (0..reqs.len()).collect::<Vec<_>>(),
            "expected reordered delivery"
        );

        for (i, out) in outputs.iter().enumerate() {
            let expected = if i % 2 == 0 {
                &payload_a[i * 512..i * 512 + 2_048]
            } else {
                &payload_b[i * 384..i * 384 + 1_536]
            };
            assert_eq!(out.as_deref().unwrap(), expected);
        }

        // Mid-batch cancel under SimVfs faults.
        let mut seen = 0usize;
        let csum = read_batch_into_slabs(&reqs, &mut slabs, |_, res| {
            let _ = res.unwrap();
            seen += 1;
            if seen == 5 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .unwrap();
        assert_eq!(csum.completed, 5);
        assert_eq!(csum.cancelled, reqs.len() - 5);

        order
    };

    // Deterministic across runs with the same seed.
    let order1 = build_and_run(0x51A7_BA7C);
    let order2 = build_and_run(0x51A7_BA7C);
    assert_eq!(order1, order2);
}

#[cfg(target_os = "linux")]
#[test]
fn std_vfs_io_uring_cancel_drain_unwind_and_canary() {
    use rizzdb_core::{DEFAULT_SLAB_BYTES, MemoryArbitrator, WorkSlab};
    use rizzdb_log::{IoReadSlot, io_uring_available, read_batch_into_slabs};
    use std::ops::ControlFlow;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[allow(clippy::disallowed_methods)]
    fn remove_dir(dir: &std::path::Path) {
        let _ = std::fs::remove_dir_all(dir);
    }

    let dir = std::env::temp_dir().join(format!("rizzdb-io-uring-cancel-{}", std::process::id()));
    remove_dir(&dir);
    let vfs = rizzdb_log::StdVfs::new(&dir).unwrap();

    let mut files = Vec::new();
    let payload: Vec<u8> = (0..65_536usize)
        .map(|i| ((i * 17) % 251) as u8 | 1)
        .collect();
    for f in 0..8usize {
        let name = format!("uring_{f}.run");
        let mut wf = vfs.create(&name).unwrap();
        wf.append(&payload).unwrap();
        wf.sync().unwrap();
        drop(wf);
        files.push(vfs.open_read(&name).unwrap());
    }
    vfs.sync_dir().unwrap();

    let arb = MemoryArbitrator::with_release_delay(8 << 20, DEFAULT_SLAB_BYTES, 2 << 20, 0);
    let mut slabs: Vec<WorkSlab> = (0..4).map(|_| arb.try_claim_work_slab().unwrap()).collect();

    let reqs: Vec<(&dyn rizzdb_log::VfsReadFile, u64, usize)> = (0..64usize)
        .map(|i| {
            (
                &*files[i % files.len()] as &dyn rizzdb_log::VfsReadFile,
                ((i * 768) % (payload.len() - 4096)) as u64,
                4096,
            )
        })
        .collect();

    // 1. Early break on 1st completion triggers 2-CQE cancel-and-drain of remaining in-flight ops.
    let cancel_sum = read_batch_into_slabs(&reqs, &mut slabs, |_, res| {
        assert_eq!(res.unwrap().len(), 4096);
        ControlFlow::Break(())
    })
    .unwrap();
    assert_eq!(cancel_sum.completed, 1);
    assert_eq!(cancel_sum.completed + cancel_sum.cancelled, 64);
    if io_uring_available() {
        assert!(cancel_sum.used_io_uring, "expected Linux io_uring backend");
    }

    // 2. Panic unwind inside `on_complete` must invoke ActiveBatch::drop cancel-and-drain cleanly.
    let panic_res = catch_unwind(AssertUnwindSafe(|| {
        let mut bufs: Vec<Vec<u8>> = (0..64).map(|_| vec![0u8; 4096]).collect();
        let mut slots: Vec<IoReadSlot<'_>> = reqs
            .iter()
            .zip(bufs.iter_mut())
            .map(|(&(f, off, _), b)| IoReadSlot::new(f, off, b.as_mut_slice()))
            .collect();
        let _ = files[0].read_batch_unordered(&mut slots, &mut |_, _| {
            panic!("intentional unwind during io_uring batch");
        });
    }));
    assert!(panic_res.is_err(), "expected caught callback panic");

    // 3. Post-drain canary and reuse of the same thread-local ring on a fresh full batch.
    for s in &mut slabs {
        s.as_mut_slice().fill(0xCC);
        assert!(s.as_slice().iter().all(|&b| b == 0xCC));
    }
    let mut verified = 0usize;
    let follow_sum = read_batch_into_slabs(&reqs, &mut slabs, |idx, res| {
        let off = reqs[idx].1 as usize;
        assert_eq!(res.unwrap(), &payload[off..off + 4096]);
        verified += 1;
        ControlFlow::Continue(())
    })
    .unwrap();
    assert_eq!(verified, 64);
    assert_eq!(follow_sum.completed, 64);
    assert_eq!(follow_sum.cancelled, 0);

    drop(slabs);
    assert_eq!(arb.snapshot().work_slab_bytes, 0);
    drop(files);
    remove_dir(&dir);
}
