//! Symlink-free directory-descriptor confinement for Unix backup targets (`ADR-0011`, `ADR-0105`).

use std::ffi::OsString;
use std::fs;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Component;
use std::path::Path;
use std::sync::Arc;

use rizzdb_core::{Error, Result};
use rustix::fs::{Mode, OFlags};

use super::{LOCK_FILE, StdVfs, io_error};

/// Removes directories newly created by [`StdVfs::open_confined_backup_dir`] if dropped before
/// [`Self::disarm`] is called. Only empty directories are removed (`AT_REMOVEDIR`), never
/// following symlinks and never touching pre-existing directories.
#[derive(Debug)]
pub struct ConfinedDirCleanup {
    created: Vec<(Arc<OwnedFd>, OsString)>,
    armed: bool,
}

impl ConfinedDirCleanup {
    /// Retains newly created directories once the backup succeeds.
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ConfinedDirCleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        while let Some((parent_fd, name)) = self.created.pop() {
            let _ = rustix::fs::unlinkat(&*parent_fd, &name, rustix::fs::AtFlags::REMOVEDIR);
            let _ = rustix::fs::fsync(&*parent_fd);
        }
    }
}

pub(super) fn validate_flat_name(name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(Error::InvalidValue {
            message: format!("invalid VFS file name: {name:?}"),
        });
    }
    Ok(())
}

fn is_regular_entry(dfd: &OwnedFd, entry: &rustix::fs::DirEntry, op: &'static str) -> Result<bool> {
    let ft = entry.file_type();
    if ft == rustix::fs::FileType::Unknown {
        let st = rustix::fs::statat(
            dfd,
            entry.file_name(),
            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(|e| io_error(op, &entry.file_name().to_string_lossy(), e))?;
        Ok(rustix::fs::FileType::from_raw_mode(st.st_mode) == rustix::fs::FileType::RegularFile)
    } else {
        Ok(ft == rustix::fs::FileType::RegularFile)
    }
}

impl StdVfs {
    /// Opens or creates a backup target strictly inside `backup_root` via component-wise
    /// `openat(..., O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` and `mkdirat` rooted at `backup_root`'s
    /// open directory descriptor (`ADR-0011`, `ADR-0105`).
    ///
    /// Rejects empty targets, NUL bytes, `..` components, paths escaping `backup_root` (including
    /// sibling prefixes), symlink or non-directory components inside `backup_root`, non-regular
    /// `LOCK` entries, and non-empty target directories (with [`Error::DatabaseExists`], creating
    /// zero extra directories or `LOCK`). Preserves `dest == backup_root` when empty.
    pub fn open_confined_backup_dir(
        backup_root: &Path,
        dest: &str,
    ) -> Result<(Self, ConfinedDirCleanup)> {
        if dest.is_empty() {
            return Err(Error::InvalidValue {
                message: "BACKUP destination must not be empty".to_owned(),
            });
        }
        if dest.contains('\0') {
            return Err(Error::InvalidValue {
                message: "BACKUP destination contains NUL byte".to_owned(),
            });
        }
        let raw = Path::new(dest);
        if raw.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(Error::InvalidValue {
                message: "BACKUP destination must not contain '..' components".to_owned(),
            });
        }
        let canon_root = fs::canonicalize(backup_root)
            .map_err(|e| io_error("backup_root", &backup_root.display().to_string(), e))?;
        let open_dir_flags =
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let root_fd =
            rustix::fs::openat(rustix::fs::CWD, &canon_root, open_dir_flags, Mode::empty())
                .map_err(|e| io_error("backup_root", &canon_root.display().to_string(), e))?;

        let rel = if raw.is_absolute() {
            raw.strip_prefix(&canon_root)
                .or_else(|_| raw.strip_prefix(backup_root))
                .map_err(|_| Error::InvalidValue {
                    message: "BACKUP destination escapes configured backup_root".to_owned(),
                })?
        } else {
            raw
        };

        let mut components = Vec::new();
        for comp in rel.components() {
            match comp {
                Component::CurDir => {}
                Component::Normal(name) => {
                    let bytes = name.as_bytes();
                    if bytes.is_empty() || bytes.contains(&b'/') || bytes.contains(&0) {
                        return Err(Error::InvalidValue {
                            message: "BACKUP destination contains invalid path component"
                                .to_owned(),
                        });
                    }
                    components.push(name);
                }
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(Error::InvalidValue {
                        message: "BACKUP destination escapes configured backup_root".to_owned(),
                    });
                }
            }
        }

        let mut cur_fd = Arc::new(root_fd);
        let mut cleanup = ConfinedDirCleanup {
            created: Vec::new(),
            armed: true,
        };
        let mut display_dir = canon_root;
        let map_open_err = |name: &std::ffi::OsStr, e: rustix::io::Errno| match e {
            rustix::io::Errno::LOOP | rustix::io::Errno::MLINK => Error::InvalidValue {
                message: "BACKUP destination must not traverse symlinks".to_owned(),
            },
            rustix::io::Errno::NOTDIR => Error::InvalidValue {
                message: "BACKUP destination component is not a directory".to_owned(),
            },
            _ => io_error("backup_dest", &name.to_string_lossy(), e),
        };

        for name in components {
            match rustix::fs::openat(&*cur_fd, name, open_dir_flags, Mode::empty()) {
                Ok(next_fd) => {
                    display_dir.push(name);
                    cur_fd = Arc::new(next_fd);
                }
                Err(rustix::io::Errno::NOENT) => {
                    match rustix::fs::mkdirat(&*cur_fd, name, Mode::RWXU) {
                        Ok(()) => {
                            cleanup
                                .created
                                .push((Arc::clone(&cur_fd), name.to_os_string()));
                            // Re-open with O_DIRECTORY | O_NOFOLLOW to defeat concurrent symlink swaps.
                            let next_fd =
                                rustix::fs::openat(&*cur_fd, name, open_dir_flags, Mode::empty())
                                    .map_err(|e| map_open_err(name, e))?;
                            rustix::fs::fsync(&*cur_fd)
                                .map_err(|e| io_error("sync_dir", &name.to_string_lossy(), e))?;
                            display_dir.push(name);
                            cur_fd = Arc::new(next_fd);
                        }
                        Err(rustix::io::Errno::EXIST) => {
                            let next_fd =
                                rustix::fs::openat(&*cur_fd, name, open_dir_flags, Mode::empty())
                                    .map_err(|e| map_open_err(name, e))?;
                            rustix::fs::fsync(&*cur_fd)
                                .map_err(|e| io_error("sync_dir", &name.to_string_lossy(), e))?;
                            display_dir.push(name);
                            cur_fd = Arc::new(next_fd);
                        }
                        Err(e) => {
                            return Err(io_error("backup_dest", &name.to_string_lossy(), e));
                        }
                    }
                }
                Err(e) => return Err(map_open_err(name, e)),
            }
        }

        // Reopen `.` so concurrent readers never share a directory seek offset.
        let list_fd = rustix::fs::openat(&*cur_fd, ".", open_dir_flags, Mode::empty())
            .map_err(|e| io_error("backup_dest", "", e))?;
        let dir_iter =
            rustix::fs::Dir::read_from(list_fd).map_err(|e| io_error("backup_dest", "", e))?;
        for entry in dir_iter {
            let entry = entry.map_err(|e| io_error("backup_dest", "", e))?;
            let bytes = entry.file_name().to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            if bytes == LOCK_FILE.as_bytes() {
                if !is_regular_entry(&cur_fd, &entry, "backup_dest")? {
                    return Err(Error::InvalidValue {
                        message: "BACKUP destination contains non-regular LOCK entry".to_owned(),
                    });
                }
                continue;
            }
            return Err(Error::DatabaseExists);
        }

        Ok((
            Self {
                dir: display_dir,
                dir_fd: Some(cur_fd),
            },
            cleanup,
        ))
    }

    pub(super) fn list_dir_fd(&self, dfd: &OwnedFd, want_regular: bool) -> Result<Vec<String>> {
        // Reopen `.` so concurrent calls never share a directory seek offset.
        let list_fd = rustix::fs::openat(
            dfd,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| io_error("list", "", e))?;
        let dir_iter = rustix::fs::Dir::read_from(list_fd).map_err(|e| io_error("list", "", e))?;
        let mut names = Vec::new();
        for entry in dir_iter {
            let entry = entry.map_err(|e| io_error("list", "", e))?;
            let raw = entry.file_name().to_bytes();
            if raw == b"." || raw == b".." {
                continue;
            }
            if is_regular_entry(dfd, &entry, "list")? == want_regular {
                names.push(String::from_utf8_lossy(raw).into_owned());
            }
        }
        names.sort();
        Ok(names)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::vfs::{Vfs, os_random_u64};
    use std::path::PathBuf;

    fn make_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rizzdb-confined-{tag}-{}-{}",
            std::process::id(),
            os_random_u64()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn open_confined_backup_dir_rejects_traversal_escape_and_symlinks() {
        let base = make_test_dir("reject");
        let root = base.join("root");
        let outside = base.join("outside");
        let sibling = base.join("root2");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&sibling).unwrap();

        std::os::unix::fs::symlink(&outside, root.join("sym_final")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("sym_mid")).unwrap();
        fs::write(root.join("file_comp"), b"x").unwrap();

        let sym_lock_dir = root.join("sym_lock");
        fs::create_dir_all(&sym_lock_dir).unwrap();
        fs::write(outside.join("lock_target"), b"").unwrap();
        std::os::unix::fs::symlink(outside.join("lock_target"), sym_lock_dir.join(LOCK_FILE))
            .unwrap();

        let dir_lock_dir = root.join("dir_lock");
        fs::create_dir_all(dir_lock_dir.join(LOCK_FILE)).unwrap();

        let bad_cases = [
            "".to_owned(),
            "snap\0bad".to_owned(),
            "../escape".to_owned(),
            "a/../b".to_owned(),
            format!("{}/../escape", root.display()),
            outside.join("ext").to_string_lossy().into_owned(),
            sibling.join("snap").to_string_lossy().into_owned(),
            "sym_final".to_owned(),
            "sym_mid/sub/deep".to_owned(),
            "file_comp/sub".to_owned(),
            "sym_lock".to_owned(),
            "dir_lock".to_owned(),
        ];
        for bad in bad_cases {
            let err = StdVfs::open_confined_backup_dir(&root, &bad).unwrap_err();
            assert!(
                matches!(err, Error::InvalidValue { .. }),
                "case {bad:?}: expected InvalidValue, got {err:?}"
            );
        }

        // Nothing escaped into `outside` or `sibling`.
        let outside_entries: Vec<_> = fs::read_dir(&outside)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(outside_entries, vec![OsString::from("lock_target")]);
        assert!(fs::read_dir(&sibling).unwrap().next().is_none());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn open_confined_backup_dir_accepts_valid_targets_and_rejects_nonempty() {
        let base = make_test_dir("valid");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();

        // Empty `dest == backup_root` succeeds without creating LOCK.
        let (_vfs, mut cleanup) =
            StdVfs::open_confined_backup_dir(&root, root.to_str().unwrap()).unwrap();
        cleanup.disarm();
        assert!(!root.join(LOCK_FILE).exists());

        // Relative, nested relative, and inside-absolute targets succeed.
        for target in [
            "snap1".to_owned(),
            "a/b/c".to_owned(),
            root.join("abs_snap").to_string_lossy().into_owned(),
        ] {
            let (_vfs, mut cleanup) = StdVfs::open_confined_backup_dir(&root, &target).unwrap();
            cleanup.disarm();
        }
        assert!(root.join("snap1").is_dir());
        assert!(root.join("a/b/c").is_dir());
        assert!(root.join("abs_snap").is_dir());

        // Non-empty targets (file, subdir, valid symlink, dangling symlink) return DatabaseExists
        // and create zero extra directories or LOCK.
        let with_file = root.join("with_file");
        fs::create_dir_all(&with_file).unwrap();
        fs::write(with_file.join("keep.txt"), b"keep").unwrap();

        let with_sub = root.join("with_sub");
        fs::create_dir_all(with_sub.join("sub")).unwrap();

        let with_sym = root.join("with_sym");
        fs::create_dir_all(&with_sym).unwrap();
        std::os::unix::fs::symlink(with_file.join("keep.txt"), with_sym.join("link")).unwrap();

        let with_dangling = root.join("with_dangling");
        fs::create_dir_all(&with_dangling).unwrap();
        std::os::unix::fs::symlink(root.join("missing"), with_dangling.join("dangling")).unwrap();

        for name in ["with_file", "with_sub", "with_sym", "with_dangling"] {
            let err = StdVfs::open_confined_backup_dir(&root, name).unwrap_err();
            assert!(
                matches!(err, Error::DatabaseExists),
                "{name}: expected DatabaseExists, got {err:?}"
            );
            assert!(!root.join(name).join(LOCK_FILE).exists(), "{name}: no LOCK");
        }
        // Non-empty `dest == backup_root` also fails with DatabaseExists.
        assert!(matches!(
            StdVfs::open_confined_backup_dir(&root, root.to_str().unwrap()),
            Err(Error::DatabaseExists)
        ));
        assert!(!root.join(LOCK_FILE).exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn std_vfs_dir_fd_full_cycle_and_inode_lock_exclusion() {
        let base = make_test_dir("cycle");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();

        let (confined, mut cleanup) = StdVfs::open_confined_backup_dir(&root, "db").unwrap();
        cleanup.disarm();
        let target = root.join("db");

        // Reject traversal names directly on descriptor-backed StdVfs.
        assert!(matches!(
            confined.create("../escape"),
            Err(Error::InvalidValue { .. })
        ));
        assert!(matches!(
            confined.exists("sub/file"),
            Err(Error::InvalidValue { .. })
        ));

        let mut f = confined.create("a").unwrap();
        f.append(b"hello").unwrap();
        f.sync().unwrap();
        drop(f);

        let mut f = confined.open("a").unwrap();
        f.append(b" world").unwrap();
        f.sync().unwrap();
        drop(f);

        let mut p = confined.create_preallocated("pre", 16).unwrap();
        assert_eq!(p.len().unwrap(), 16);
        p.sync().unwrap();
        drop(p);

        assert_eq!(
            confined.open_read("a").unwrap().read_all().unwrap(),
            b"hello world"
        );
        confined.rename("a", "b").unwrap();
        assert!(!confined.exists("a").unwrap());
        assert!(confined.exists("b").unwrap());
        confined.remove("pre").unwrap();
        assert!(!confined.exists("pre").unwrap());

        fs::create_dir(target.join("subdir")).unwrap();
        std::os::unix::fs::symlink(root.join("nope"), target.join("dangling")).unwrap();
        assert!(confined.exists("dangling").unwrap());
        assert_eq!(confined.list().unwrap(), vec!["b".to_owned()]);
        assert_eq!(
            confined.list_other().unwrap(),
            vec!["dangling".to_owned(), "subdir".to_owned()]
        );
        confined.sync_dir().unwrap();

        // `(dev, ino)` lock exclusion works across descriptor-backed and pathname StdVfs.
        let pathname = StdVfs::new(&target).unwrap();
        let guard = confined.lock().unwrap();
        assert!(matches!(pathname.lock(), Err(Error::DatabaseLocked { .. })));
        drop(guard);
        let guard2 = pathname.lock().unwrap();
        assert!(matches!(confined.lock(), Err(Error::DatabaseLocked { .. })));
        drop(guard2);

        // Descriptor-backed lock rejects symlinked LOCK atomically.
        fs::remove_file(target.join(LOCK_FILE)).unwrap();
        fs::write(root.join("outside_lock"), b"").unwrap();
        std::os::unix::fs::symlink(root.join("outside_lock"), target.join(LOCK_FILE)).unwrap();
        assert!(confined.lock().is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn confined_dir_cleanup_removes_only_new_empty_dirs_unless_disarmed() {
        let base = make_test_dir("cleanup");
        let root = base.join("root");
        let existing = root.join("existing");
        fs::create_dir_all(&existing).unwrap();

        {
            let (_vfs, _cleanup) =
                StdVfs::open_confined_backup_dir(&root, "existing/new1/new2").unwrap();
            assert!(existing.join("new1/new2").is_dir());
        }
        assert!(existing.is_dir(), "pre-existing dir must remain");
        assert!(
            !existing.join("new1").exists(),
            "newly created empty dirs must be removed on armed drop"
        );

        {
            let (_vfs, mut cleanup) =
                StdVfs::open_confined_backup_dir(&root, "existing/keep1/keep2").unwrap();
            cleanup.disarm();
        }
        assert!(
            existing.join("keep1/keep2").is_dir(),
            "disarmed cleanup must keep created dirs"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
