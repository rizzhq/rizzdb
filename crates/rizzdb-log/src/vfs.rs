//! The file system seam (ADR-0011). A [`Vfs`] is one flat directory; names are file names.

// StdVfs is the only engine code allowed to touch std::fs and OS randomness (ADR-0011).
#![allow(clippy::disallowed_methods)]

mod batch;
#[cfg(unix)]
mod confined;
#[cfg(target_os = "linux")]
mod io_uring;

#[cfg(target_os = "linux")]
pub use batch::IoUringFileRef;
pub use batch::{
    IoBatchComplete, IoBatchSummary, IoReadSlot, MAX_SLAB_BATCH_WAVE, execute_sequential_batch,
    read_batch_into_slabs,
};
#[cfg(unix)]
pub use confined::ConfinedDirCleanup;
#[cfg(unix)]
use confined::validate_flat_name;
#[cfg(target_os = "linux")]
pub use io_uring::io_uring_available;

/// Returns `false` on non-Linux platforms (Linux `io_uring` is unavailable; `ADR-0123`).
#[cfg(not(target_os = "linux"))]
#[must_use]
pub fn io_uring_available() -> bool {
    false
}

/// Draws a cryptographically secure `u64` from the OS CSPRNG (`ADR-0011`, `ADR-0050`).
///
/// Fails loudly rather than returning predictable or zero-entropy bytes if the OS CSPRNG fails.
#[expect(
    clippy::expect_used,
    reason = "OS CSPRNG failure is fatal; engine must never emit zero-entropy random values"
)]
pub(crate) fn os_random_u64() -> u64 {
    #[cfg(kani)]
    {
        kani::any()
    }
    #[cfg(not(kani))]
    {
        let mut buf = [0u8; 8];
        getrandom::fill(&mut buf).expect("OS CSPRNG unavailable");
        u64::from_le_bytes(buf)
    }
}

#[cfg(unix)]
use batch::FdDrainBarrier;
#[cfg(unix)]
use std::collections::VecDeque;
use std::collections::{BTreeMap, BTreeSet};
#[cfg(unix)]
use std::fs::{self, File, OpenOptions};
#[cfg(unix)]
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
#[cfg(target_os = "linux")]
use std::os::fd::AsFd;
#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::os::unix::fs::{FileExt, MetadataExt};
#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
#[cfg(unix)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::{Condvar, OnceLock};

use rizzdb_core::{Error, Result};

/// A directory of files.
pub trait Vfs: Send + Sync {
    /// Creates a new empty file. Fails if the name exists.
    fn create(&self, name: &str) -> Result<Box<dyn VfsFile>>;
    /// Opens an existing file for reading and appending.
    fn open(&self, name: &str) -> Result<Box<dyn VfsFile>>;
    /// Creates a new file **preallocated** with `len` zero bytes (written, not sparse): its
    /// appends overwrite the zeros from offset 0 on (and extend
    /// the file past `len`), so a later `sync_data` need not record a size change. The
    /// caller syncs it. Its length and reads cover the whole file, zeros included. Fails if the
    /// name exists. The default creates a plain file (appends at its end): the same content
    /// without the zero tail.
    fn create_preallocated(&self, name: &str, len: u64) -> Result<Box<dyn VfsFile>> {
        let _ = len;
        self.create(name)
    }
    /// Opens an existing file for reading only: a handle that threads share (`Sync`), for
    /// immutable files such as LSM runs. It reads the
    /// file's current content; whether it keeps working after the name is removed is not part
    /// of the contract (callers delete a file only once no handle reads it).
    ///
    /// The default serializes the reads of one handle through a mutex over [`Vfs::open`];
    /// [`StdVfs`] and [`crate::SimVfs`] return lock-free shared handles.
    fn open_read(&self, name: &str) -> Result<Box<dyn VfsReadFile>> {
        // lock: leaf (serializes default VfsFile read_at fallback)
        Ok(Box::new(LockedRead(std::sync::Mutex::new(
            self.open(name)?,
        ))))
    }
    /// Lists file names, sorted.
    fn list(&self) -> Result<Vec<String>>;
    /// The names of the directory's entries that are not regular files (sub-directories,
    /// symbolic links, special files), sorted: an engine makes none, so `create` refuses a
    /// directory that holds one. The default is none (a file system of files only); a
    /// wrapper forwards it.
    fn list_other(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
    /// Renames a file, replacing `to` if it exists.
    fn rename(&self, from: &str, to: &str) -> Result<()>;
    /// Removes a file.
    fn remove(&self, name: &str) -> Result<()>;
    /// Makes directory changes (create, remove, rename) durable.
    fn sync_dir(&self) -> Result<()>;
    /// Whether WAL segments here should be preallocated by default: `true`
    /// for real files ([`StdVfs`]), where it saves a size change per `sync_data`; `false` (the
    /// default) for the simulated file system, whose files live in memory.
    fn prefers_preallocation(&self) -> bool {
        false
    }
    /// 64 random bits (WAL segment salts). `SimVfs`: from a seeded stream separate from its
    /// fault decisions; `StdVfs`: from the OS (ADR-0011, amended by docs/internals/storage-and-wal.md).
    fn random_u64(&self) -> u64;
    /// Takes the directory's exclusive lock (docs/internals/storage-and-wal.md), held until the
    /// returned guard drops. Required, with no default, so no wrapper can lose it.
    /// [`StdVfs`] locks the file [`LOCK_FILE`], which it creates if missing and never deletes;
    /// `SimVfs` keeps a flag in its shared state, which a crash clears.
    ///
    /// # Errors
    ///
    /// `DatabaseLocked` while a guard of this directory is alive, in this process or in another
    /// one; `Io` for any other failure.
    fn lock(&self) -> Result<Box<dyn VfsLock>>;
    /// Whether `name` exists: a stat, not a listing (docs/internals/storage-and-wal.md). Required,
    /// like [`Vfs::lock`].
    ///
    /// # Errors
    ///
    /// I/O errors other than "not found".
    fn exists(&self, name: &str) -> Result<bool>;
    /// Places the first `len` bytes of `name` in `dest` as the new file `to` (docs/internals/storage-and-wal.md
    /// decision 3; the online backup's primitive). The caller guarantees that those bytes
    /// are durable and never change (write-once files: runs, `.sys`, `.idx`, `.tbl`, sealed
    /// segments). On `Ok` the content is durable in `dest`; its directory entry is durable
    /// after `dest.sync_dir()`, which the caller runs (once for many exports). Required, like
    /// [`Vfs::lock`]; a wrapper forwards it or calls [`copy_export`].
    ///
    /// Every implementation copies (docs/internals/storage-and-wal.md amendments) and returns the bytes
    /// copied, `len`.
    ///
    /// # Errors
    ///
    /// `Io` if `name` is missing or shorter than `len` (`SimVfs`: has fewer than `len`
    /// durable bytes), if `to` exists in `dest`, or for any read, write or sync failure. A
    /// failed export may leave a partial `to` in `dest`; the caller removes it.
    fn export(&self, name: &str, len: u64, dest: &dyn Vfs, to: &str) -> Result<u64>;
}

/// The chunk [`copy_export`] reads and appends at a time.
const EXPORT_CHUNK: usize = 1 << 20;

/// The shared copy of [`Vfs::export`]: reads the first `len` bytes of `name` from `src`
/// (`open_read`, `read_into` in 1 MiB chunks), creates `to` in `dest`, appends them and
/// `sync`s it. Returns `len`. The directory entry is left to the caller's `dest.sync_dir()`.
///
/// # Errors
///
/// `Io` if `name` is shorter than `len` (checked before `to` is created), and the errors of
/// the reads, the create, the appends and the sync.
pub fn copy_export(src: &dyn Vfs, name: &str, len: u64, dest: &dyn Vfs, to: &str) -> Result<u64> {
    let file = src.open_read(name)?;
    let have = file.len()?;
    if have < len {
        return Err(io_error(
            "export",
            name,
            format!("{have} bytes, {len} to export"),
        ));
    }
    let mut out = dest.create(to)?;
    let mut buf = vec![0u8; usize::try_from(len).unwrap_or(usize::MAX).min(EXPORT_CHUNK)];
    let mut at = 0u64;
    while at < len {
        let want = usize::try_from(len - at)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        let n = file.read_into(at, &mut buf[..want])?;
        if n == 0 {
            return Err(io_error(
                "export",
                name,
                "the file shrank during the export",
            ));
        }
        out.append(&buf[..n])?;
        at += n as u64;
    }
    out.sync()?;
    Ok(len)
}

/// The name of [`StdVfs`]'s lock file (docs/internals/storage-and-wal.md). It is not an id-named, segment or manifest
/// name: no reader parses it, the bootstrap's leftover removal and every cleanup skip it, and
/// it is never deleted (deleting it would let a second process lock a new inode while the
/// first still holds the old one).
pub const LOCK_FILE: &str = "LOCK";

/// A held directory lock ([`Vfs::lock`]); dropping it releases the lock.
pub trait VfsLock: Send + Sync {}

/// An open file. Writes only append.
pub trait VfsFile: Send {
    /// Current length.
    fn len(&self) -> Result<u64>;
    /// Whether the file is empty.
    fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
    /// Reads the whole file.
    fn read_all(&self) -> Result<Vec<u8>>;
    /// `len` bytes at `offset` of the current content; short if the content ends earlier,
    /// empty if `offset` is past the end. Allocates only for the bytes actually available.
    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>>;
    /// Appends bytes.
    fn append(&mut self, data: &[u8]) -> Result<()>;
    /// Makes the file's content durable.
    fn sync(&mut self) -> Result<()>;
    /// Makes the content durable without forcing unrelated metadata (`fdatasync`); the length
    /// of appended data is included.
    fn sync_data(&mut self) -> Result<()>;
    /// A handle that makes this file's content durable from another thread, while this handle
    /// keeps appending (ADR-0023 decision 2.3: the durability leader syncs
    /// with no lock held). Its `sync_data` has this file's own `sync_data` semantics, crash
    /// model included; it covers at least every byte appended before the call.
    ///
    /// # Errors
    ///
    /// I/O errors (`StdVfs`: the descriptor could not be duplicated).
    fn sync_handle(&self) -> Result<Box<dyn SyncHandle>>;
}

/// A shared handle that syncs one open file (see [`VfsFile::sync_handle`]).
pub trait SyncHandle: Send + Sync {
    /// The file's `sync_data`: every byte appended before the call is durable on `Ok`.
    ///
    /// # Errors
    ///
    /// I/O errors; after one, the bytes not yet durable must be assumed lost (the WAL fails
    /// permanently, ADR-0023 decision 2.3).
    fn sync_data(&self) -> Result<()>;
}

/// A shared read-only handle of an existing file (see [`Vfs::open_read`]).
pub trait VfsReadFile: Send + Sync {
    /// Current length.
    fn len(&self) -> Result<u64>;
    /// Whether the file is empty.
    fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
    /// `len` bytes at `offset`, with [`VfsFile::read_at`]'s rules: short if the content ends
    /// earlier, empty if `offset` is past the end, allocating only for the bytes available.
    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>>;
    /// The whole content (its current length, then one read).
    fn read_all(&self) -> Result<Vec<u8>> {
        let len = usize::try_from(self.len()?).unwrap_or(usize::MAX);
        self.read_at(0, len)
    }
    /// Reads up to `buf.len()` bytes at `offset` into `buf`; returns the bytes read (short at
    /// the end of the content, 0 past it). Default: [`VfsReadFile::read_at`] and a copy.
    fn read_into(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let bytes = self.read_at(offset, buf.len())?;
        buf[..bytes.len()].copy_from_slice(&bytes);
        Ok(bytes.len())
    }
    /// A hint that `len` bytes at `offset` will be read soon: the file system may start reading
    /// them in the background, so that several reads are in flight on a disk whose reads are
    /// latency-bound. Changes nothing a read returns. Default: nothing.
    fn will_need(&self, offset: u64, len: u64) {
        let _ = (offset, len);
    }
    /// Whether [`VfsReadFile::read_many`] executes multiple ranges concurrently across OS I/O
    /// threads (`ADR-0011`). Default: `false` (deterministic/simulated file systems); `true` on
    /// [`StdVfs`] read handles and wrappers that forward `read_many`.
    fn supports_parallel_reads(&self) -> bool {
        false
    }
    /// Reads every `(offset, len)` range in `ranges`, returning their bytes in the same order,
    /// each with [`VfsReadFile::read_at`]'s rules (short at EOF, empty past EOF). Default: calls
    /// [`VfsReadFile::read_at`] in order.
    fn read_many(&self, ranges: &[(u64, usize)]) -> Result<Vec<Vec<u8>>> {
        let mut out = Vec::with_capacity(ranges.len());
        for &(offset, len) in ranges {
            out.push(self.read_at(offset, len)?);
        }
        Ok(out)
    }
    /// Reads every `(file, offset, len)` span in `requests` across one or more handles, returning
    /// their bytes in the same order, each with [`VfsReadFile::read_at`]'s rules. Default: calls
    /// `file.read_at(offset, len)` in order; [`StdVfs`] executes multi-span batches concurrently
    /// across its bounded OS `pread` pool (`ADR-0011`).
    fn read_many_files(
        &self,
        requests: &[(Arc<dyn VfsReadFile>, u64, usize)],
    ) -> Result<Vec<Vec<u8>>> {
        let mut out = Vec::with_capacity(requests.len());
        for (file, offset, len) in requests {
            out.push(file.read_at(*offset, *len)?);
        }
        Ok(out)
    }
    /// Whether this handle provides a native batch reader (`io_uring` or `SimVfs` batch
    /// simulation) rather than inheriting the default sequential fallback (`ADR-0123`).
    fn supports_batch_reads(&self) -> bool {
        self.supports_parallel_reads()
    }
    /// Executes a closure-scoped multi-file read batch into caller-borrowed buffers (`ADR-0123`).
    ///
    /// Completions may be delivered to `on_complete` out of order; returning
    /// `ControlFlow::Break(())` cancels remaining in-flight operations and drains all kernel
    /// completions before returning. Every file handle and buffer in `ops` stays pinned for the
    /// entire call, including through early exit or panic unwind.
    ///
    /// Default: sequential [`execute_sequential_batch`]. [`StdVfs`] on Linux executes via
    /// closure-scoped `io_uring` (with transparent `pread` fallback); [`crate::SimVfs`] executes
    /// via deterministic fault-injecting batch simulation.
    fn read_batch_unordered(
        &self,
        ops: &mut [IoReadSlot<'_>],
        on_complete: &mut IoBatchComplete<'_>,
    ) -> Result<IoBatchSummary> {
        execute_sequential_batch(ops, on_complete)
    }
    /// Returns the lifetime-bound OS file descriptor, name, and `FdDrainBarrier` when this
    /// handle is backed directly by a Linux OS read file (forwarded by transparent wrappers).
    #[cfg(target_os = "linux")]
    #[doc(hidden)]
    fn io_uring_file(&self) -> Option<IoUringFileRef<'_>> {
        None
    }
}

/// The default [`Vfs::open_read`] handle: an appendable handle behind a mutex.
struct LockedRead(std::sync::Mutex<Box<dyn VfsFile>>);

impl LockedRead {
    fn file(&self) -> std::sync::MutexGuard<'_, Box<dyn VfsFile>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl VfsReadFile for LockedRead {
    fn len(&self) -> Result<u64> {
        self.file().len()
    }

    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.file().read_at(offset, len)
    }
}

pub(crate) fn io_error(op: &'static str, file: &str, e: impl std::fmt::Display) -> Error {
    Error::io(op, file.to_owned(), e.to_string())
}

/// A [`Vfs`] over a real directory. Unix only: it syncs directories by opening them.
#[cfg(unix)]
#[derive(Clone, Debug)]
pub struct StdVfs {
    dir: PathBuf,
    dir_fd: Option<Arc<OwnedFd>>,
}

/// The `(dev, ino)` pairs of the lock files this process holds through [`StdVfs::lock`]
/// (docs/internals/storage-and-wal.md): checked before `flock`, so a second lock in the same process is refused even
/// where `flock` is emulated by POSIX locks that do not exclude within one process (Linux NFS).
/// Keying by inode avoids pathname canonicalization TOCTOU and matches pathname and descriptor
/// handles on the same directory.
#[cfg(unix)]
static HELD_LOCKS: std::sync::Mutex<std::collections::BTreeSet<(u64, u64)>> =
    // lock: leaf (process-wide HELD_LOCKS table)
    std::sync::Mutex::new(std::collections::BTreeSet::new());

#[cfg(unix)]
fn held_locks() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<(u64, u64)>> {
    HELD_LOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The directories whose sync a failed [`create_dir_durable`] of this process still owes
/// (canonical paths): the parents of the levels it made, or found made by a concurrent
/// creator, and did not get to sync. A later call syncs those among its path's ancestors.
#[cfg(unix)]
static OWED_SYNCS: std::sync::Mutex<std::collections::BTreeSet<PathBuf>> =
    // lock: leaf (process-wide OWED_SYNCS table)
    std::sync::Mutex::new(std::collections::BTreeSet::new());

#[cfg(unix)]
fn owed_syncs() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<PathBuf>> {
    OWED_SYNCS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `dir` as the owed set names it (canonical where it resolves).
#[cfg(unix)]
fn owed_name(dir: &Path) -> PathBuf {
    fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
}

/// Creates `path` and its missing ancestors, then calls `sync` on the parent of each directory
/// the probe found missing, deepest first: a new directory's entry is durable only once its
/// parent is synced. The parent of `path` is synced also when `path` exists, so a retry
/// after a failed or interrupted first attempt still makes its entry durable. `.` components
/// and a trailing slash are dropped first.
///
/// The levels are created one by one with `create_dir`, shallowest first; a level whose
/// `create_dir` finds it existing was made by someone else (batch D review, finding 1). The
/// first failure is returned: `create_dir` on `path`, or `sync_dir` on the parent whose sync
/// failed.
///
/// A failed call removes nothing: a concurrent creator of the same path, whose `create_dir`
/// found a level this call made and who returned `Ok`, keeps its directory (a removal here
/// could take it away after that `Ok`). The syncs the failed call did not get to are owed
/// instead ([`OWED_SYNCS`]): the next call in this process whose path lies below such a
/// directory syncs it too, after its own, so a retry still makes every level's entry
/// durable. A retry in another process syncs the parent of `path` only.
#[cfg(unix)]
fn create_dir_durable(path: &Path, sync: &dyn Fn(&Path) -> std::io::Result<()>) -> Result<()> {
    create_dir_durable_probed(path, sync, &|| {})
}

/// [`create_dir_durable`] with a test seam that runs between the probe and the creation.
#[cfg(unix)]
fn create_dir_durable_probed(
    path: &Path,
    sync: &dyn Fn(&Path) -> std::io::Result<()>,
    after_probe: &dyn Fn(),
) -> Result<()> {
    let created = |e| io_error("create_dir", &path.display().to_string(), e);
    // `a/db/.` would probe `a/db/.` and then `a`, never `a/db` (batch D review, finding 3).
    let normal: PathBuf = path.components().collect();
    let path = normal.as_path();
    // The missing directories, deepest first.
    let mut missing = Vec::new();
    let mut at = path;
    while !at.try_exists().map_err(created)? {
        missing.push(at);
        match at.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => at = parent,
            _ => break,
        }
    }
    after_probe();
    fn parent_of(dir: &Path) -> Option<&Path> {
        match dir.parent() {
            Some(parent) if parent.as_os_str().is_empty() => Some(Path::new(".")),
            parent => parent,
        }
    }
    // The directories to sync: the parent of each level the probe found missing (deepest
    // first), or of `path` when it exists; then what an earlier failed call owes among the
    // path's ancestors.
    let to_sync = if missing.is_empty() {
        &[path][..]
    } else {
        &missing[..]
    };
    let mut parents: Vec<&Path> = to_sync.iter().filter_map(|dir| parent_of(dir)).collect();
    // A failure from here on owes the syncs it did not get to.
    let owe = |parents: &[&Path]| {
        let mut owed = owed_syncs();
        for parent in parents {
            owed.insert(owed_name(parent));
        }
    };
    for (made, dir) in missing.iter().rev().enumerate() {
        match fs::create_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => {
                // The parents of the levels made so far (the last `made` of `missing`).
                owe(&parents[parents.len().saturating_sub(made)..]);
                return Err(created(e));
            }
        }
    }
    if !path.is_dir() {
        owe(&parents);
        return Err(created(ErrorKind::AlreadyExists.into()));
    }
    if !owed_syncs().is_empty() {
        let mut level = parent_of(path);
        while let Some(dir) = level {
            if !parents.contains(&dir) && owed_syncs().contains(&owed_name(dir)) {
                parents.push(dir);
            }
            level = if dir == Path::new(".") {
                None
            } else {
                parent_of(dir)
            };
        }
    }
    for (done, parent) in parents.iter().enumerate() {
        if let Err(e) = sync(parent) {
            owe(&parents[done..]);
            return Err(io_error("sync_dir", &parent.display().to_string(), e));
        }
        owed_syncs().remove(&owed_name(parent));
    }
    Ok(())
}

/// [`StdVfs::lock`]'s guard: the locked file and its entry in [`HELD_LOCKS`].
#[cfg(unix)]
struct StdLock {
    key: (u64, u64),
    file: Option<File>,
}

#[cfg(unix)]
impl VfsLock for StdLock {}

#[cfg(unix)]
impl Drop for StdLock {
    fn drop(&mut self) {
        // Closing the file releases the `flock`; then the process-wide entry goes.
        drop(self.file.take());
        held_locks().remove(&self.key);
    }
}

#[cfg(unix)]
impl StdVfs {
    /// Uses `dir`, creating it if it does not exist. A created directory, and each ancestor it
    /// created, is made durable: the parent of each is synced. The parent of
    /// `dir` is synced also when `dir` exists, so a retry after a failed first call still makes
    /// its entry durable.
    ///
    /// A failed call removes nothing (a concurrent `new` of the same path that returned `Ok`
    /// keeps its directory) and owes the syncs it did not get to: a retry in this process
    /// syncs them too. A retry in another process (the first one died, or gave up) guarantees
    /// the sync of `dir`'s parent only: an ancestor the failed call created may stay unsynced.
    ///
    /// # Errors
    ///
    /// `Io` with op `create_dir` if a directory cannot be created, or `sync_dir` naming the
    /// parent whose sync failed.
    pub fn new(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        create_dir_durable(&dir, &|parent| File::open(parent)?.sync_all())?;
        Ok(Self { dir, dir_fd: None })
    }

    /// Opens an existing directory strictly for read-only inspection without creating directories,
    /// opening `LOCK`, or syncing any parent directory (`docs/internals/storage-and-wal.md`).
    ///
    /// # Errors
    ///
    /// `Io` if `dir` does not exist or is not a directory.
    pub fn open_read_only(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        let meta = fs::metadata(&dir)
            .map_err(|e| io_error("open_read_only", &dir.display().to_string(), e))?;
        if !meta.is_dir() {
            return Err(io_error(
                "open_read_only",
                &dir.display().to_string(),
                "path is not a directory",
            ));
        }
        Ok(Self { dir, dir_fd: None })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}

#[cfg(unix)]
impl Vfs for StdVfs {
    fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        let file = match &self.dir_fd {
            Some(dfd) => {
                use rustix::fs::{Mode, OFlags};
                validate_flat_name(name)?;
                let fd = rustix::fs::openat(
                    &**dfd,
                    name,
                    OFlags::RDWR
                        | OFlags::APPEND
                        | OFlags::CREATE
                        | OFlags::EXCL
                        | OFlags::NOFOLLOW
                        | OFlags::CLOEXEC,
                    Mode::RUSR | Mode::WUSR,
                )
                .map_err(|e| io_error("create", name, e))?;
                File::from(fd)
            }
            None => OpenOptions::new()
                .read(true)
                .append(true)
                .create_new(true)
                .open(self.path(name))
                .map_err(|e| io_error("create", name, e))?,
        };
        Ok(Box::new(StdFile {
            name: name.to_owned(),
            file: Arc::new(file),
            at: None,
            in_flight: Arc::new(FdDrainBarrier::new()),
        }))
    }

    fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        let file = match &self.dir_fd {
            Some(dfd) => {
                use rustix::fs::{Mode, OFlags};
                validate_flat_name(name)?;
                let fd = rustix::fs::openat(
                    &**dfd,
                    name,
                    OFlags::RDWR | OFlags::APPEND | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(|e| io_error("open", name, e))?;
                File::from(fd)
            }
            None => OpenOptions::new()
                .read(true)
                .append(true)
                .open(self.path(name))
                .map_err(|e| io_error("open", name, e))?,
        };
        Ok(Box::new(StdFile {
            name: name.to_owned(),
            file: Arc::new(file),
            at: None,
            in_flight: Arc::new(FdDrainBarrier::new()),
        }))
    }

    fn create_preallocated(&self, name: &str, len: u64) -> Result<Box<dyn VfsFile>> {
        let file = match &self.dir_fd {
            Some(dfd) => {
                use rustix::fs::{Mode, OFlags};
                validate_flat_name(name)?;
                let fd = rustix::fs::openat(
                    &**dfd,
                    name,
                    OFlags::RDWR
                        | OFlags::CREATE
                        | OFlags::EXCL
                        | OFlags::NOFOLLOW
                        | OFlags::CLOEXEC,
                    Mode::RUSR | Mode::WUSR,
                )
                .map_err(|e| io_error("create", name, e))?;
                File::from(fd)
            }
            None => OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(self.path(name))
                .map_err(|e| io_error("create", name, e))?,
        };
        // Zeros written, so the blocks are allocated (a sparse `set_len` would allocate them,
        // and change metadata, at the first sync of each).
        let chunk = vec![0u8; 1 << 20];
        let mut written = 0u64;
        while written < len {
            let n = usize::try_from((len - written).min(chunk.len() as u64)).unwrap_or(0);
            if let Err(e) = file.write_all_at(&chunk[..n], written) {
                drop(file);
                match &self.dir_fd {
                    Some(dfd) => {
                        let _ = rustix::fs::unlinkat(&**dfd, name, rustix::fs::AtFlags::empty());
                    }
                    None => {
                        let _ = fs::remove_file(self.path(name));
                    }
                }
                return Err(io_error("preallocate", name, e));
            }
            written += n as u64;
        }
        Ok(Box::new(StdFile {
            name: name.to_owned(),
            file: Arc::new(file),
            at: Some(0),
            in_flight: Arc::new(FdDrainBarrier::new()),
        }))
    }

    fn open_read(&self, name: &str) -> Result<Box<dyn VfsReadFile>> {
        let file = match &self.dir_fd {
            Some(dfd) => {
                use rustix::fs::{Mode, OFlags};
                validate_flat_name(name)?;
                let fd = rustix::fs::openat(
                    &**dfd,
                    name,
                    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(|e| io_error("open_read", name, e))?;
                File::from(fd)
            }
            None => File::open(self.path(name)).map_err(|e| io_error("open_read", name, e))?,
        };
        Ok(Box::new(StdFile {
            name: name.to_owned(),
            file: Arc::new(file),
            at: None,
            in_flight: Arc::new(FdDrainBarrier::new()),
        }))
    }

    fn list(&self) -> Result<Vec<String>> {
        if let Some(dfd) = &self.dir_fd {
            return self.list_dir_fd(dfd, true);
        }
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.dir).map_err(|e| io_error("list", "", e))? {
            let entry = entry.map_err(|e| io_error("list", "", e))?;
            if entry
                .file_type()
                .map_err(|e| io_error("list", "", e))?
                .is_file()
            {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
        names.sort();
        Ok(names)
    }

    fn list_other(&self) -> Result<Vec<String>> {
        if let Some(dfd) = &self.dir_fd {
            return self.list_dir_fd(dfd, false);
        }
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.dir).map_err(|e| io_error("list", "", e))? {
            let entry = entry.map_err(|e| io_error("list", "", e))?;
            if !entry
                .file_type()
                .map_err(|e| io_error("list", "", e))?
                .is_file()
            {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
        names.sort();
        Ok(names)
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        if let Some(dfd) = &self.dir_fd {
            validate_flat_name(from)?;
            validate_flat_name(to)?;
            return rustix::fs::renameat(&**dfd, from, &**dfd, to)
                .map_err(|e| io_error("rename", from, e));
        }
        fs::rename(self.path(from), self.path(to)).map_err(|e| io_error("rename", from, e))
    }

    fn remove(&self, name: &str) -> Result<()> {
        if let Some(dfd) = &self.dir_fd {
            validate_flat_name(name)?;
            return rustix::fs::unlinkat(&**dfd, name, rustix::fs::AtFlags::empty())
                .map_err(|e| io_error("remove", name, e));
        }
        fs::remove_file(self.path(name)).map_err(|e| io_error("remove", name, e))
    }

    fn sync_dir(&self) -> Result<()> {
        if let Some(dfd) = &self.dir_fd {
            return rustix::fs::fsync(&**dfd).map_err(|e| io_error("sync_dir", "", e));
        }
        File::open(&self.dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| io_error("sync_dir", "", e))
    }

    fn random_u64(&self) -> u64 {
        os_random_u64()
    }

    fn prefers_preallocation(&self) -> bool {
        true
    }

    /// `flock(LOCK_EX | LOCK_NB)` on `LOCK` (`File::try_lock`), after the process-wide `(dev, ino)`
    /// set.
    fn lock(&self) -> Result<Box<dyn VfsLock>> {
        let locked = |why: &str| Error::DatabaseLocked {
            message: format!("{}: {why}", self.dir.display()),
        };
        let file = {
            use rustix::fs::{Mode, OFlags};
            let flags = OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let mode = Mode::RUSR | Mode::WUSR;
            let fd = match &self.dir_fd {
                Some(dfd) => rustix::fs::openat(&**dfd, LOCK_FILE, flags, mode),
                None => rustix::fs::open(self.path(LOCK_FILE), flags, mode),
            }
            .map_err(|e| io_error("lock", LOCK_FILE, e))?;
            File::from(fd)
        };
        let meta = file
            .metadata()
            .map_err(|e| io_error("lock", LOCK_FILE, e))?;
        if !meta.file_type().is_file() {
            return Err(Error::InvalidValue {
                message: "database LOCK entry is not a regular file".to_owned(),
            });
        }
        let key = (meta.dev(), meta.ino());
        if !held_locks().insert(key) {
            return Err(locked("held by this process"));
        }
        // From here on the guard removes the entry, whatever happens.
        let mut guard = StdLock { key, file: None };
        match file.try_lock() {
            Ok(()) => {
                guard.file = Some(file);
                Ok(Box::new(guard))
            }
            Err(std::fs::TryLockError::WouldBlock) => Err(locked("held by another process")),
            Err(std::fs::TryLockError::Error(e)) => Err(io_error("lock", LOCK_FILE, e)),
        }
    }

    fn exists(&self, name: &str) -> Result<bool> {
        if let Some(dfd) = &self.dir_fd {
            validate_flat_name(name)?;
            return match rustix::fs::statat(&**dfd, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => Ok(true),
                Err(rustix::io::Errno::NOENT) => Ok(false),
                Err(e) => Err(io_error("exists", name, e)),
            };
        }
        self.path(name)
            .try_exists()
            .map_err(|e| io_error("exists", name, e))
    }

    /// A copy ([`copy_export`]); hard links are not used.
    fn export(&self, name: &str, len: u64, dest: &dyn Vfs, to: &str) -> Result<u64> {
        copy_export(self, name, len, dest, to)
    }
}

/// Worker threads backing [`StdFile::read_many`] (`ADR-0011` OS VFS boundary).
#[cfg(unix)]
const READ_POOL_WORKERS: usize = 16;

/// Reads `len` bytes at `offset` from `file` (clamped by `file_len`, short on EOF).
#[cfg(unix)]
fn pread_range(file: &File, name: &str, file_len: u64, offset: u64, len: usize) -> Result<Vec<u8>> {
    let available = file_len.saturating_sub(offset);
    let mut buf = vec![0; len.min(usize::try_from(available).unwrap_or(usize::MAX))];
    let mut filled = 0;
    while filled < buf.len() {
        match file.read_at(&mut buf[filled..], offset + filled as u64) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(io_error("read_at", name, e)),
        }
    }
    buf.truncate(filled);
    Ok(buf)
}

#[cfg(unix)]
enum ReadWork {
    SingleFile {
        file: Arc<File>,
        name: String,
        file_len: u64,
        ranges: Vec<(u64, usize)>,
    },
    MultiFile {
        requests: Vec<(Arc<dyn VfsReadFile>, u64, usize)>,
    },
}

#[cfg(unix)]
impl ReadWork {
    fn len(&self) -> usize {
        match self {
            Self::SingleFile { ranges, .. } => ranges.len(),
            Self::MultiFile { requests } => requests.len(),
        }
    }

    fn read_one(&self, i: usize) -> Result<Vec<u8>> {
        match self {
            Self::SingleFile {
                file,
                name,
                file_len,
                ranges,
            } => {
                let (offset, len) = ranges[i];
                pread_range(file, name, *file_len, offset, len)
            }
            Self::MultiFile { requests } => {
                let (file, offset, len) = &requests[i];
                file.read_at(*offset, *len)
            }
        }
    }
}

#[cfg(unix)]
struct ReadBatch {
    work: ReadWork,
    next: AtomicUsize,
    done: AtomicUsize,
    results: Vec<Mutex<Option<Result<Vec<u8>>>>>,
    finished: (Mutex<bool>, Condvar),
}

#[cfg(unix)]
impl ReadBatch {
    fn work(&self) {
        let total = self.work.len();
        loop {
            let i = self.next.fetch_add(1, Ordering::Relaxed);
            if i >= total {
                break;
            }
            let res = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.work.read_one(i)
            })) {
                Ok(r) => r,
                Err(_) => Err(Error::io(
                    "pread",
                    String::new(),
                    "read pool worker panicked during pread".to_owned(),
                )),
            };
            {
                let mut slot = self.results[i]
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *slot = Some(res);
            }
            if self.done.fetch_add(1, Ordering::AcqRel) + 1 == total {
                let (lock, cvar) = &self.finished;
                let mut ready = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *ready = true;
                cvar.notify_all();
            }
        }
    }
}

/// Process-wide bounded `pread` pool initialized lazily on the first multi-range
/// [`StdFile::read_many`] or [`StdFile::read_many_files`] call. The calling thread participates in
/// [`ReadBatch::work`], so a batch can never deadlock even when every worker is busy serving other
/// batches.
#[cfg(unix)]
struct ReadPool {
    queue: Arc<(Mutex<VecDeque<Arc<ReadBatch>>>, Condvar)>,
}

#[cfg(unix)]
impl ReadPool {
    fn new() -> Self {
        let queue: Arc<(Mutex<VecDeque<Arc<ReadBatch>>>, Condvar)> =
            // lock: leaf (read_many worker queue)
            Arc::new((Mutex::new(VecDeque::new()), Condvar::new()));
        for i in 0..READ_POOL_WORKERS {
            let queue = Arc::clone(&queue);
            let _ = std::thread::Builder::new()
                .name(format!("rizzdb-pread-{i}"))
                .spawn(move || {
                    let (lock, cvar) = &*queue;
                    loop {
                        let batch = {
                            let mut q = lock
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            loop {
                                while q
                                    .front()
                                    .is_some_and(|b| b.next.load(Ordering::Relaxed) >= b.work.len())
                                {
                                    q.pop_front();
                                }
                                if let Some(b) = q.front() {
                                    break Arc::clone(b);
                                }
                                q = cvar
                                    .wait(q)
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                            }
                        };
                        batch.work();
                    }
                });
        }
        Self { queue }
    }

    fn execute_work(&self, work: ReadWork) -> Result<Vec<Vec<u8>>> {
        let total = work.len();
        // lock: leaf (read_many per-slot results)
        let results = (0..total).map(|_| Mutex::new(None)).collect();
        let batch = Arc::new(ReadBatch {
            work,
            next: AtomicUsize::new(0),
            done: AtomicUsize::new(0),
            results,
            // lock: leaf (read_many completion condvar)
            finished: (Mutex::new(false), Condvar::new()),
        });
        {
            let (lock, cvar) = &*self.queue;
            let mut q = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            q.push_back(Arc::clone(&batch));
            for _ in 1..total.min(READ_POOL_WORKERS + 1) {
                cvar.notify_one();
            }
        }
        batch.work();
        {
            let (lock, cvar) = &batch.finished;
            let mut ready = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !*ready {
                ready = cvar
                    .wait(ready)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
        // Release the queue's reference to `batch` (and its file handles) promptly.
        {
            let (lock, _) = &*self.queue;
            let mut q = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(pos) = q.iter().position(|b| Arc::ptr_eq(b, &batch)) {
                q.remove(pos);
            }
        }
        let mut out = Vec::with_capacity(total);
        for slot in &batch.results {
            let res = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .expect("every read range completed");
            out.push(res?);
        }
        Ok(out)
    }

    fn execute(
        &self,
        file: Arc<File>,
        name: String,
        file_len: u64,
        ranges: &[(u64, usize)],
    ) -> Result<Vec<Vec<u8>>> {
        self.execute_work(ReadWork::SingleFile {
            file,
            name,
            file_len,
            ranges: ranges.to_vec(),
        })
    }

    fn execute_files(
        &self,
        requests: &[(Arc<dyn VfsReadFile>, u64, usize)],
    ) -> Result<Vec<Vec<u8>>> {
        self.execute_work(ReadWork::MultiFile {
            requests: requests.to_vec(),
        })
    }
}

#[cfg(unix)]
fn read_pool() -> &'static ReadPool {
    static POOL: OnceLock<ReadPool> = OnceLock::new();
    POOL.get_or_init(ReadPool::new)
}

#[cfg(unix)]
struct StdFile {
    name: String,
    file: Arc<File>,
    /// A preallocated file's write position (`pwrite`); `None`: appends (`O_APPEND`).
    at: Option<u64>,
    /// In-flight `io_uring` SQE barrier drained before closing the descriptor (`ADR-0123`).
    in_flight: Arc<FdDrainBarrier>,
}

#[cfg(unix)]
impl Drop for StdFile {
    fn drop(&mut self) {
        self.in_flight.wait_zero();
    }
}

#[cfg(unix)]
impl VfsFile for StdFile {
    fn len(&self) -> Result<u64> {
        Ok(self
            .file
            .metadata()
            .map_err(|e| io_error("len", &self.name, e))?
            .len())
    }

    fn read_all(&self) -> Result<Vec<u8>> {
        let mut file = &*self.file;
        let mut data = Vec::new();
        file.seek(SeekFrom::Start(0))
            .and_then(|_| file.read_to_end(&mut data))
            .map_err(|e| io_error("read", &self.name, e))?;
        Ok(data)
    }

    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let file_len = VfsFile::len(self)?;
        pread_range(&self.file, &self.name, file_len, offset, len)
    }

    fn append(&mut self, data: &[u8]) -> Result<()> {
        if let Some(at) = self.at.as_mut() {
            self.file
                .write_all_at(data, *at)
                .map_err(|e| io_error("append", &self.name, e))?;
            *at += data.len() as u64;
            return Ok(());
        }
        (&*self.file)
            .write_all(data)
            .map_err(|e| io_error("append", &self.name, e))
    }

    fn sync(&mut self) -> Result<()> {
        self.file
            .sync_all()
            .map_err(|e| io_error("sync", &self.name, e))
    }

    fn sync_data(&mut self) -> Result<()> {
        self.file
            .sync_data()
            .map_err(|e| io_error("sync_data", &self.name, e))
    }

    fn sync_handle(&self) -> Result<Box<dyn SyncHandle>> {
        // A duplicated descriptor shares the open file description: `fdatasync` on it covers
        // every write through the original.
        let file = self
            .file
            .try_clone()
            .map_err(|e| io_error("sync_handle", &self.name, e))?;
        Ok(Box::new(StdSyncHandle {
            name: self.name.clone(),
            file,
        }))
    }
}

/// [`StdFile::sync_handle`]'s handle: a duplicated descriptor (`File::try_clone`).
#[cfg(unix)]
struct StdSyncHandle {
    name: String,
    file: File,
}

#[cfg(unix)]
impl SyncHandle for StdSyncHandle {
    fn sync_data(&self) -> Result<()> {
        self.file
            .sync_data()
            .map_err(|e| io_error("sync_data", &self.name, e))
    }
}

// `File` reads through `&self` (`pread`), so one handle serves every thread.
#[cfg(unix)]
impl VfsReadFile for StdFile {
    fn len(&self) -> Result<u64> {
        VfsFile::len(self)
    }

    /// Asynchronous page-cache readahead hint (`posix_fadvise(WILLNEED)` on Linux/FreeBSD,
    /// `fcntl(F_RDADVISE)` on macOS/Darwin). Errors are ignored (advisory hint only).
    fn will_need(&self, offset: u64, len: u64) {
        if let Some(len) = std::num::NonZeroU64::new(len) {
            #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
            {
                let _ = rustix::fs::fadvise(
                    &*self.file,
                    offset,
                    Some(len),
                    rustix::fs::Advice::WillNeed,
                );
            }
            #[cfg(target_vendor = "apple")]
            {
                let _ = rustix::fs::fcntl_rdadvise(&*self.file, offset, len.get());
            }
            #[cfg(not(any(
                target_os = "linux",
                target_os = "android",
                target_os = "freebsd",
                target_vendor = "apple"
            )))]
            {
                let _ = (offset, len);
            }
        }
    }

    fn supports_parallel_reads(&self) -> bool {
        true
    }

    fn supports_batch_reads(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            io_uring::io_uring_available()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    fn read_many(&self, ranges: &[(u64, usize)]) -> Result<Vec<Vec<u8>>> {
        match ranges {
            [] => Ok(Vec::new()),
            &[(offset, len)] => Ok(vec![VfsFile::read_at(self, offset, len)?]),
            _ => {
                let file_len = VfsFile::len(self)?;
                read_pool().execute(Arc::clone(&self.file), self.name.clone(), file_len, ranges)
            }
        }
    }

    fn read_many_files(
        &self,
        requests: &[(Arc<dyn VfsReadFile>, u64, usize)],
    ) -> Result<Vec<Vec<u8>>> {
        match requests {
            [] => Ok(Vec::new()),
            [(file, offset, len)] => Ok(vec![file.read_at(*offset, *len)?]),
            _ => read_pool().execute_files(requests),
        }
    }

    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        VfsFile::read_at(self, offset, len)
    }

    /// `pread` straight into `buf` (no intermediate `Vec`).
    fn read_into(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        // No file reaches past `i64::MAX` (where `pread` rejects the offset): nothing to read.
        let want = buf.len().min(
            usize::try_from(i64::MAX as u64 - offset.min(i64::MAX as u64)).unwrap_or(usize::MAX),
        );
        let mut filled = 0;
        while filled < want {
            match self
                .file
                .read_at(&mut buf[filled..want], offset + filled as u64)
            {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(io_error("read_at", &self.name, e)),
            }
        }
        Ok(filled)
    }

    fn read_batch_unordered(
        &self,
        ops: &mut [IoReadSlot<'_>],
        on_complete: &mut IoBatchComplete<'_>,
    ) -> Result<IoBatchSummary> {
        #[cfg(target_os = "linux")]
        {
            io_uring::execute_io_uring_batch(ops, on_complete)
        }
        #[cfg(not(target_os = "linux"))]
        {
            execute_sequential_batch(ops, on_complete)
        }
    }

    #[cfg(target_os = "linux")]
    fn io_uring_file(&self) -> Option<IoUringFileRef<'_>> {
        Some(IoUringFileRef::new(
            self.file.as_fd(),
            &self.name,
            &self.in_flight,
        ))
    }
}

struct OverlayBuf {
    data: rizzdb_core::AccountingBuf,
}

impl OverlayBuf {
    fn from_slice(
        src: &[u8],
        memory: Arc<rizzdb_core::MemoryManager>,
        class: rizzdb_core::MemoryClass,
    ) -> Self {
        Self {
            data: rizzdb_core::AccountingBuf::from_slice(src, memory, class),
        }
    }

    fn zeroed(
        len: usize,
        memory: Arc<rizzdb_core::MemoryManager>,
        class: rizzdb_core::MemoryClass,
    ) -> Self {
        let mut data = rizzdb_core::AccountingBuf::with_capacity(len, memory, class);
        data.resize(len, 0);
        Self { data }
    }

    fn write_at(&mut self, at: usize, bytes: &[u8]) -> Result<usize> {
        let end = at
            .checked_add(bytes.len())
            .ok_or_else(|| io_error("append", "overlay", "file offset overflow"))?;
        if end > self.data.len() {
            self.data.resize(end, 0);
        }
        self.data[at..end].copy_from_slice(bytes);
        Ok(end)
    }

    fn extend(&mut self, bytes: &[u8]) {
        self.data.extend_from_slice(bytes);
    }
}

enum OverlayEntry {
    File(Arc<Mutex<OverlayBuf>>),
    Deleted,
}

/// Copy-on-write in-memory [`Vfs`] overlay over a read-only backing [`Vfs`] (`docs/internals/storage-and-wal.md`).
///
/// Unmodified files are read directly through the backing [`Vfs::open_read`] without copying.
/// Every mutating operation (`create`, `create_preallocated`, `open`, `rename`, `remove`,
/// `sync_dir`, `lock`) stays strictly in memory in [`rizzdb_core::AccountingBuf`] buffers metered
/// against the supplied [`rizzdb_core::MemoryManager`] (`ADR-0113`), so zero writes, locks, or
/// directory syncs can reach the backing store by construction.
pub struct ReadOnlyOverlayVfs {
    base: Arc<dyn Vfs>,
    entries: Mutex<BTreeMap<String, OverlayEntry>>,
    locked: Arc<AtomicBool>,
    memory: Arc<rizzdb_core::MemoryManager>,
    class: rizzdb_core::MemoryClass,
    cancel: Option<Arc<AtomicBool>>,
}

impl ReadOnlyOverlayVfs {
    /// Wraps `base` in a strictly non-mutating copy-on-write overlay whose in-memory buffers are
    /// metered in `memory` under `class` (`ADR-0088`, `ADR-0113`).
    pub fn new(
        base: Arc<dyn Vfs>,
        memory: Arc<rizzdb_core::MemoryManager>,
        class: rizzdb_core::MemoryClass,
    ) -> Self {
        Self {
            base,
            // lock: leaf (ReadOnlyOverlayVfs overlay table)
            entries: Mutex::new(BTreeMap::new()),
            locked: Arc::new(AtomicBool::new(false)),
            memory,
            class,
            cancel: None,
        }
    }

    /// Attaches a cooperative cancellation flag checked on every VFS and file operation.
    ///
    /// When tripped, operations abort promptly with [`Error::QueryCancelled`].
    #[must_use]
    pub fn with_cancel(mut self, cancel: Option<Arc<AtomicBool>>) -> Self {
        self.cancel = cancel;
        self
    }

    #[inline]
    fn check_cancel(&self) -> Result<()> {
        check_overlay_cancel(self.cancel.as_deref())
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, OverlayEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn new_buf(&self, data: &[u8]) -> Arc<Mutex<OverlayBuf>> {
        // lock: leaf (ReadOnlyOverlayVfs file buffer)
        Arc::new(Mutex::new(OverlayBuf::from_slice(
            data,
            Arc::clone(&self.memory),
            self.class,
        )))
    }

    fn new_buf_zeroed(&self, len: usize) -> Arc<Mutex<OverlayBuf>> {
        // lock: leaf (ReadOnlyOverlayVfs file buffer)
        Arc::new(Mutex::new(OverlayBuf::zeroed(
            len,
            Arc::clone(&self.memory),
            self.class,
        )))
    }
}

#[inline]
fn check_overlay_cancel(cancel: Option<&AtomicBool>) -> Result<()> {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(Error::query_cancelled(
            rizzdb_core::CancelKind::UserRequest,
            "offline verify cancelled",
        ));
    }
    Ok(())
}

struct OverlayLock(Arc<AtomicBool>);

impl VfsLock for OverlayLock {}

impl Drop for OverlayLock {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct OverlayFile {
    buf: Arc<Mutex<OverlayBuf>>,
    at: Option<usize>,
    cancel: Option<Arc<AtomicBool>>,
}

struct OverlaySyncHandle;

impl SyncHandle for OverlaySyncHandle {
    fn sync_data(&self) -> Result<()> {
        Ok(())
    }
}

fn read_slice(buf: &[u8], offset: u64, len: usize) -> Vec<u8> {
    let Ok(start) = usize::try_from(offset) else {
        return Vec::new();
    };
    if start >= buf.len() || len == 0 {
        return Vec::new();
    }
    let end = start.saturating_add(len).min(buf.len());
    buf[start..end].to_vec()
}

impl VfsFile for OverlayFile {
    fn len(&self) -> Result<u64> {
        check_overlay_cancel(self.cancel.as_deref())?;
        let buf = self
            .buf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(buf.data.len() as u64)
    }

    fn read_all(&self) -> Result<Vec<u8>> {
        check_overlay_cancel(self.cancel.as_deref())?;
        let buf = self
            .buf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(buf.data.to_vec())
    }

    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        check_overlay_cancel(self.cancel.as_deref())?;
        let buf = self
            .buf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(read_slice(&buf.data, offset, len))
    }

    fn append(&mut self, data: &[u8]) -> Result<()> {
        check_overlay_cancel(self.cancel.as_deref())?;
        let mut buf = self
            .buf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(at) = self.at.as_mut() {
            *at = buf.write_at(*at, data)?;
        } else {
            buf.extend(data);
        }
        Ok(())
    }

    fn sync(&mut self) -> Result<()> {
        check_overlay_cancel(self.cancel.as_deref())
    }

    fn sync_data(&mut self) -> Result<()> {
        check_overlay_cancel(self.cancel.as_deref())
    }

    fn sync_handle(&self) -> Result<Box<dyn SyncHandle>> {
        check_overlay_cancel(self.cancel.as_deref())?;
        Ok(Box::new(OverlaySyncHandle))
    }
}

struct OverlayReadFile {
    buf: Arc<Mutex<OverlayBuf>>,
    cancel: Option<Arc<AtomicBool>>,
}

impl VfsReadFile for OverlayReadFile {
    fn len(&self) -> Result<u64> {
        check_overlay_cancel(self.cancel.as_deref())?;
        let buf = self
            .buf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(buf.data.len() as u64)
    }

    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        check_overlay_cancel(self.cancel.as_deref())?;
        let buf = self
            .buf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(read_slice(&buf.data, offset, len))
    }
}

struct CancellableReadFile {
    inner: Box<dyn VfsReadFile>,
    cancel: Arc<AtomicBool>,
}

impl VfsReadFile for CancellableReadFile {
    fn len(&self) -> Result<u64> {
        check_overlay_cancel(Some(&self.cancel))?;
        self.inner.len()
    }

    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        check_overlay_cancel(Some(&self.cancel))?;
        self.inner.read_at(offset, len)
    }
}

fn remap_io_op(op: &'static str, err: Error) -> Error {
    match err {
        Error::Io(mut io) => {
            io.op = op;
            Error::Io(io)
        }
        other => other,
    }
}

impl Vfs for ReadOnlyOverlayVfs {
    fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        self.check_cancel()?;
        let mut entries = self.entries();
        let exists = match entries.get(name) {
            Some(OverlayEntry::File(_)) => true,
            Some(OverlayEntry::Deleted) => false,
            None => self
                .base
                .exists(name)
                .map_err(|e| remap_io_op("create", e))?,
        };
        if exists {
            return Err(io_error("create", name, "file already exists"));
        }
        let buf = self.new_buf(&[]);
        entries.insert(name.to_owned(), OverlayEntry::File(Arc::clone(&buf)));
        Ok(Box::new(OverlayFile {
            buf,
            at: None,
            cancel: self.cancel.clone(),
        }))
    }

    fn create_preallocated(&self, name: &str, len: u64) -> Result<Box<dyn VfsFile>> {
        self.check_cancel()?;
        let mut entries = self.entries();
        let exists = match entries.get(name) {
            Some(OverlayEntry::File(_)) => true,
            Some(OverlayEntry::Deleted) => false,
            None => self
                .base
                .exists(name)
                .map_err(|e| remap_io_op("create", e))?,
        };
        if exists {
            return Err(io_error("create", name, "file already exists"));
        }
        let alloc_len = usize::try_from(len)
            .map_err(|_| io_error("preallocate", name, "preallocation size overflows usize"))?;
        let buf = self.new_buf_zeroed(alloc_len);
        entries.insert(name.to_owned(), OverlayEntry::File(Arc::clone(&buf)));
        Ok(Box::new(OverlayFile {
            buf,
            at: Some(0),
            cancel: self.cancel.clone(),
        }))
    }

    fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        self.check_cancel()?;
        let mut entries = self.entries();
        match entries.get(name) {
            Some(OverlayEntry::File(buf)) => Ok(Box::new(OverlayFile {
                buf: Arc::clone(buf),
                at: None,
                cancel: self.cancel.clone(),
            })),
            Some(OverlayEntry::Deleted) => Err(io_error("open", name, "not found")),
            None => {
                let data = self
                    .base
                    .open_read(name)
                    .and_then(|f| f.read_all())
                    .map_err(|e| remap_io_op("open", e))?;
                let buf = self.new_buf(&data);
                entries.insert(name.to_owned(), OverlayEntry::File(Arc::clone(&buf)));
                Ok(Box::new(OverlayFile {
                    buf,
                    at: None,
                    cancel: self.cancel.clone(),
                }))
            }
        }
    }

    fn open_read(&self, name: &str) -> Result<Box<dyn VfsReadFile>> {
        self.check_cancel()?;
        let entries = self.entries();
        match entries.get(name) {
            Some(OverlayEntry::File(buf)) => Ok(Box::new(OverlayReadFile {
                buf: Arc::clone(buf),
                cancel: self.cancel.clone(),
            })),
            Some(OverlayEntry::Deleted) => Err(io_error("open_read", name, "not found")),
            None => {
                drop(entries);
                let inner = self.base.open_read(name)?;
                match &self.cancel {
                    Some(cancel) => Ok(Box::new(CancellableReadFile {
                        inner,
                        cancel: Arc::clone(cancel),
                    })),
                    None => Ok(inner),
                }
            }
        }
    }

    fn list(&self) -> Result<Vec<String>> {
        self.check_cancel()?;
        let entries = self.entries();
        let mut names: BTreeSet<String> = self.base.list()?.into_iter().collect();
        for (name, entry) in &*entries {
            match entry {
                OverlayEntry::File(_) => {
                    names.insert(name.clone());
                }
                OverlayEntry::Deleted => {
                    names.remove(name);
                }
            }
        }
        Ok(names.into_iter().collect())
    }

    fn list_other(&self) -> Result<Vec<String>> {
        self.check_cancel()?;
        self.base.list_other()
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.check_cancel()?;
        let mut entries = self.entries();
        let buf = match entries.get(from) {
            Some(OverlayEntry::File(buf)) => Arc::clone(buf),
            Some(OverlayEntry::Deleted) => return Err(io_error("rename", from, "not found")),
            None => {
                let data = self
                    .base
                    .open_read(from)
                    .and_then(|f| f.read_all())
                    .map_err(|e| remap_io_op("rename", e))?;
                self.new_buf(&data)
            }
        };
        if from == to {
            entries.insert(from.to_owned(), OverlayEntry::File(buf));
            return Ok(());
        }
        entries.insert(from.to_owned(), OverlayEntry::Deleted);
        entries.insert(to.to_owned(), OverlayEntry::File(buf));
        Ok(())
    }

    fn remove(&self, name: &str) -> Result<()> {
        self.check_cancel()?;
        let mut entries = self.entries();
        match entries.get(name) {
            Some(OverlayEntry::File(_)) => {
                entries.insert(name.to_owned(), OverlayEntry::Deleted);
                Ok(())
            }
            Some(OverlayEntry::Deleted) => Err(io_error("remove", name, "not found")),
            None => {
                if self
                    .base
                    .exists(name)
                    .map_err(|e| remap_io_op("remove", e))?
                {
                    entries.insert(name.to_owned(), OverlayEntry::Deleted);
                    Ok(())
                } else {
                    Err(io_error("remove", name, "not found"))
                }
            }
        }
    }

    fn sync_dir(&self) -> Result<()> {
        self.check_cancel()
    }

    fn prefers_preallocation(&self) -> bool {
        false
    }

    fn random_u64(&self) -> u64 {
        self.base.random_u64()
    }

    fn lock(&self) -> Result<Box<dyn VfsLock>> {
        self.check_cancel()?;
        if self
            .locked
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(Error::DatabaseLocked {
                message: "read-only overlay already locked".to_owned(),
            });
        }
        Ok(Box::new(OverlayLock(Arc::clone(&self.locked))))
    }

    fn exists(&self, name: &str) -> Result<bool> {
        let entries = self.entries();
        match entries.get(name) {
            Some(OverlayEntry::File(_)) => Ok(true),
            Some(OverlayEntry::Deleted) => Ok(false),
            None => self.base.exists(name),
        }
    }

    fn export(&self, name: &str, len: u64, dest: &dyn Vfs, to: &str) -> Result<u64> {
        copy_export(self, name, len, dest, to)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Creating a directory syncs the parent of each directory it created,
    /// deepest first, so the new entries survive a crash; an existing directory syncs its
    /// parent only; a failing sync fails the creation and names `sync_dir` and the parent.
    #[test]
    fn create_dir_durable_syncs_each_created_directory_s_parent() {
        let root = std::env::temp_dir().join(format!("rizzdb-dir-durable-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let synced = std::sync::Mutex::new(Vec::new());
        let record = |p: &Path| {
            synced.lock().unwrap().push(p.to_path_buf());
            Ok(())
        };
        let deep = root.join("a").join("b").join("c");
        create_dir_durable(&deep, &record).unwrap();
        assert!(deep.is_dir());
        assert_eq!(
            *synced.lock().unwrap(),
            vec![root.join("a").join("b"), root.join("a"), root.clone()],
            "one sync per created directory's parent, deepest first"
        );
        synced.lock().unwrap().clear();
        create_dir_durable(&deep, &record).unwrap();
        assert_eq!(
            *synced.lock().unwrap(),
            vec![root.join("a").join("b")],
            "the directory exists: its parent only"
        );
        let failing = |_: &Path| Err(std::io::Error::other("injected sync failure"));
        let e = create_dir_durable(&root.join("d"), &failing).unwrap_err();
        match e {
            Error::Io(io) => {
                assert_eq!(io.op, "sync_dir");
                assert_eq!(io.file, root.display().to_string());
                assert_eq!(io.message, "injected sync failure");
            }
            other => panic!("{other:?}"),
        }
        assert!(root.join("d").is_dir(), "a failed creation removes nothing");
        synced.lock().unwrap().clear();
        create_dir_durable(&root.join("d"), &record).unwrap();
        assert_eq!(*synced.lock().unwrap(), vec![root.clone()], "the retry");
        fs::remove_dir_all(&root).unwrap();
    }

    /// A first attempt that created two levels and whose
    /// parent sync failed leaves them and owes their parents' syncs, so the retry (which finds
    /// both existing) syncs the directory's parent and the owed one; the next call syncs the
    /// directory's parent only.
    #[test]
    fn a_retry_after_a_failed_parent_sync_syncs_the_parents_again() {
        let root = std::env::temp_dir().join(format!("rizzdb-dir-retry-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let failing = |_: &Path| Err(std::io::Error::other("injected sync failure"));
        let dir = root.join("a").join("db");
        assert!(create_dir_durable(&dir, &failing).is_err());
        assert!(dir.is_dir(), "the failed attempt removes nothing");
        let synced = std::sync::Mutex::new(Vec::new());
        let record = |p: &Path| {
            synced.lock().unwrap().push(p.to_path_buf());
            Ok(())
        };
        create_dir_durable(&dir, &record).unwrap();
        assert_eq!(
            *synced.lock().unwrap(),
            vec![root.join("a"), root.clone()],
            "the retry syncs the parent of every level the failed attempt made"
        );
        synced.lock().unwrap().clear();
        create_dir_durable(&dir, &record).unwrap();
        assert_eq!(*synced.lock().unwrap(), vec![root.join("a")]);
        fs::remove_dir_all(&root).unwrap();
    }

    fn fresh_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("rizzdb-dir-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("a fresh test directory");
        root
    }

    /// A creator that returned `Ok` keeps its directory when a concurrent creator of the same
    /// path fails (the failing one removes nothing): the other one running between the
    /// failing one's probe and its creation (the probe seam), after it made the levels (inside
    /// its failing sync: the other's `create_dir` finds them made), and on real threads.
    /// The levels the probe found missing all have their parent synced, whoever made them.
    #[test]
    fn a_failed_creation_leaves_a_concurrent_creator_s_directory() {
        let root = fresh_root("concurrent");
        let failing = |_: &Path| Err(std::io::Error::other("injected sync failure"));
        let ok = |_: &Path| Ok(());
        let dir = root.join("r").join("db");
        let other = || create_dir_durable(&dir, &ok).unwrap();
        let e = create_dir_durable_probed(&dir, &failing, &other).unwrap_err();
        assert!(matches!(&e, Error::Io(io) if io.op == "sync_dir"), "{e:?}");
        assert!(dir.is_dir(), "the other creator's directory is removed");
        // The failing creator made the levels; the other one found them and returned `Ok`
        // before the failure.
        let dir = root.join("s").join("db");
        let other_then_fail = |_: &Path| {
            create_dir_durable(&dir, &ok).unwrap();
            Err(std::io::Error::other("injected sync failure"))
        };
        assert!(create_dir_durable(&dir, &other_then_fail).is_err());
        assert!(dir.is_dir(), "the other creator's directory is removed");
        let synced = std::sync::Mutex::new(Vec::new());
        let record = |p: &Path| {
            synced.lock().unwrap().push(p.to_path_buf());
            Ok(())
        };
        let dir = root.join("t").join("db");
        let other = || create_dir_durable(&dir, &ok).unwrap();
        create_dir_durable_probed(&dir, &record, &other).unwrap();
        assert_eq!(*synced.lock().unwrap(), vec![root.join("t"), root.clone()]);
        // Two threads, one whose syncs fail: after an `Ok` the directory is there.
        for round in 0..200 {
            let dir = root.join(format!("race-{round}")).join("db");
            std::thread::scope(|s| {
                s.spawn(|| {
                    let _ = create_dir_durable(&dir, &failing);
                });
                s.spawn(|| {
                    create_dir_durable(&dir, &ok).unwrap();
                    assert!(dir.is_dir(), "round {round}");
                });
            });
            assert!(dir.is_dir(), "round {round}: removed after the other's Ok");
        }
        fs::remove_dir_all(&root).unwrap();
    }

    /// A creation that fails below a level this call made leaves that level and owes its
    /// parent's sync (a name too long for the file system fails the second `create_dir`): the
    /// next creation below it syncs the owed parent too. The same after a failed sync, whatever
    /// appeared in the new directory meanwhile.
    #[test]
    fn a_failed_creation_owes_the_syncs_it_did_not_reach() {
        let root = fresh_root("create-fails");
        let ok = |_: &Path| Ok(());
        let dir = root.join("a").join("x".repeat(300));
        let e = create_dir_durable(&dir, &ok).unwrap_err();
        assert!(
            matches!(&e, Error::Io(io) if io.op == "create_dir"),
            "{e:?}"
        );
        assert!(root.join("a").is_dir(), "the level this call made stays");
        let synced = std::sync::Mutex::new(Vec::new());
        let record = |p: &Path| {
            synced.lock().unwrap().push(p.to_path_buf());
            Ok(())
        };
        create_dir_durable(&root.join("a").join("db"), &record).unwrap();
        assert_eq!(
            *synced.lock().unwrap(),
            vec![root.join("a"), root.clone()],
            "the new level's parent, then the owed one"
        );
        synced.lock().unwrap().clear();
        let dir = root.join("b").join("db");
        let foreign = |_: &Path| {
            fs::write(dir.join("LOCK"), b"x").unwrap();
            Err(std::io::Error::other("injected sync failure"))
        };
        let e = create_dir_durable(&dir, &foreign).unwrap_err();
        assert!(matches!(&e, Error::Io(io) if io.op == "sync_dir"), "{e:?}");
        assert!(dir.join("LOCK").is_file(), "the file stays");
        create_dir_durable(&dir, &record).unwrap();
        assert_eq!(*synced.lock().unwrap(), vec![root.join("b"), root.clone()]);
        fs::remove_dir_all(&root).unwrap();
    }

    /// `.` components and a trailing slash are dropped
    /// before the probe, so `root/a/db/.` on a fresh path is created with each level's parent
    /// synced (by the retry of a failed attempt too).
    #[test]
    fn a_path_with_dot_components_is_created() {
        let root = fresh_root("dot");
        let failing = |_: &Path| Err(std::io::Error::other("injected sync failure"));
        let dir = root.join("a").join("db").join(".");
        assert!(create_dir_durable(&dir, &failing).is_err());
        assert!(root.join("a").join("db").is_dir());
        let synced = std::sync::Mutex::new(Vec::new());
        let record = |p: &Path| {
            synced.lock().unwrap().push(p.to_path_buf());
            Ok(())
        };
        create_dir_durable(&dir, &record).unwrap();
        assert!(root.join("a").join("db").is_dir());
        assert_eq!(*synced.lock().unwrap(), vec![root.join("a"), root.clone()]);
        synced.lock().unwrap().clear();
        let dir = PathBuf::from(format!("{}/b/./db/", root.display()));
        create_dir_durable(&dir, &record).unwrap();
        assert_eq!(*synced.lock().unwrap(), vec![root.join("b"), root.clone()]);
        fs::remove_dir_all(&root).unwrap();
    }

    /// Per docs/internals/storage-and-wal.md, a second lock of one directory is refused in the same
    /// process (through another `StdVfs` of the same path, a relative spelling included),
    /// the guard's drop releases it, and `LOCK` stays.
    #[test]
    fn std_lock_excludes_within_the_process() {
        let dir = std::env::temp_dir().join(format!("rizzdb-stdvfs-lock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let a = StdVfs::new(&dir).unwrap();
        let b = StdVfs::new(dir.join(".")).unwrap();
        assert!(!a.exists(LOCK_FILE).unwrap());
        let guard = a.lock().unwrap();
        assert!(a.exists(LOCK_FILE).unwrap());
        match b.lock() {
            Err(Error::DatabaseLocked { message }) => {
                assert!(message.contains("this process"), "{message}");
            }
            Err(e) => panic!("{e:?}"),
            Ok(_) => panic!("a second lock in the process"),
        }
        drop(guard);
        let guard = b.lock().unwrap();
        drop(guard);
        assert_eq!(
            a.list().unwrap(),
            vec![LOCK_FILE.to_owned()],
            "never deleted"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The `flock` itself excludes another open file description, without the process-wide
    /// set (what another process sees).
    #[test]
    fn std_lock_flock_excludes_another_description() {
        let dir = std::env::temp_dir().join(format!("rizzdb-stdvfs-flock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let a = StdVfs::new(&dir).unwrap();
        let guard = a.lock().unwrap();
        let other = File::open(a.path(LOCK_FILE)).unwrap();
        assert!(matches!(
            other.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(guard);
        other.try_lock().unwrap();
        drop(other);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn std_lock_rejects_symlink_lock() {
        let dir =
            std::env::temp_dir().join(format!("rizzdb-stdvfs-symlink-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target.txt");
        fs::write(&target, b"victim").unwrap();
        std::os::unix::fs::symlink(&target, dir.join(LOCK_FILE)).unwrap();

        let vfs_dirfd = StdVfs::new(&dir).unwrap();
        assert!(
            vfs_dirfd.lock().is_err(),
            "dir_fd lock must reject symlink LOCK"
        );
        let vfs_path = StdVfs {
            dir: dir.clone(),
            dir_fd: None,
        };
        assert!(
            vfs_path.lock().is_err(),
            "pathname fallback lock must reject symlink LOCK with O_NOFOLLOW"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn std_vfs_smoke() {
        let dir = std::env::temp_dir().join(format!("rizzdb-stdvfs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let vfs = StdVfs::new(&dir).unwrap();
        let mut f = vfs.create("a").unwrap();
        assert!(vfs.create("a").is_err());
        f.append(b"hello ").unwrap();
        f.append(b"world").unwrap();
        f.sync().unwrap();
        assert_eq!(f.read_all().unwrap(), b"hello world");
        assert_eq!(f.len().unwrap(), 11);
        vfs.rename("a", "b").unwrap();
        vfs.sync_dir().unwrap();
        assert_eq!(vfs.list().unwrap(), vec!["b".to_owned()]);
        let mut g = vfs.open("b").unwrap();
        let handle = g.sync_handle().unwrap();
        g.append(b"!").unwrap();
        handle.sync_data().unwrap();
        drop(g);
        handle.sync_data().unwrap();
        let g = vfs.open("b").unwrap();
        assert_eq!(g.read_all().unwrap(), b"hello world!");
        vfs.remove("b").unwrap();
        assert!(vfs.list().unwrap().is_empty());
        // A preallocated file is zero-filled; appends overwrite from offset 0.
        let mut p = vfs.create_preallocated("p", 4096).unwrap();
        assert_eq!(p.len().unwrap(), 4096);
        p.append(b"abc").unwrap();
        p.append(b"de").unwrap();
        p.sync_data().unwrap();
        let data = p.read_all().unwrap();
        assert_eq!((&data[..5], data.len()), (&b"abcde"[..], 4096));
        assert!(data[5..].iter().all(|b| *b == 0));
        assert!(vfs.create_preallocated("p", 10).is_err(), "exists");
        vfs.remove("p").unwrap();
        assert!(matches!(vfs.open("b"), Err(Error::Io(io)) if io.op == "open"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn std_file_read_many_reads_ranges_truncates_eof_and_handles_concurrency() {
        let dir = std::env::temp_dir().join(format!("rizzdb-read-many-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let vfs = StdVfs::new(&dir).unwrap();
        let data: Vec<u8> = (0..262_144u32)
            .map(|i| ((i.wrapping_mul(31) ^ (i >> 7)) & 0xFF) as u8)
            .collect();
        {
            let mut f = vfs.create("data").unwrap();
            f.append(&data).unwrap();
            f.sync().unwrap();
        }
        let f: Arc<dyn VfsReadFile> = Arc::from(vfs.open_read("data").unwrap());
        assert!(f.supports_parallel_reads());
        assert!(f.read_many(&[]).unwrap().is_empty());
        assert_eq!(
            f.read_many(&[(1234, 567)]).unwrap(),
            vec![data[1234..1801].to_vec()]
        );

        let mut ranges: Vec<(u64, usize)> = (0..36)
            .map(|i| {
                let off = ((i * 7919) % 250_000) as u64;
                let len = 17 + (i * 193) % 4096;
                (off, len)
            })
            .collect();
        // Edge cases: zero-length, exact EOF, straddling EOF, past EOF.
        ranges.push((4096, 0));
        ranges.push((data.len() as u64 - 16, 16));
        ranges.push((data.len() as u64 - 10, 64));
        ranges.push((data.len() as u64 + 100, 32));

        let expected: Vec<Vec<u8>> = ranges
            .iter()
            .map(|&(off, len)| f.read_at(off, len).unwrap())
            .collect();
        assert_eq!(f.read_many(&ranges).unwrap(), expected);

        let handles: Vec<_> = (0..8)
            .map(|_| {
                let f = Arc::clone(&f);
                let ranges = ranges.clone();
                let expected = expected.clone();
                std::thread::spawn(move || {
                    for _ in 0..20 {
                        assert_eq!(f.read_many(&ranges).unwrap(), expected);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn std_file_read_many_files_reads_across_multiple_files_concurrently() {
        let dir =
            std::env::temp_dir().join(format!("rizzdb-read-many-files-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let vfs = StdVfs::new(&dir).unwrap();
        let mut files: Vec<Arc<dyn VfsReadFile>> = Vec::new();
        let mut blobs: Vec<Vec<u8>> = Vec::new();
        for fidx in 0..4u32 {
            let name = format!("part-{fidx}");
            let data: Vec<u8> = (0..65_536u32)
                .map(|i| ((i.wrapping_mul(29 + fidx * 7) ^ (fidx << 4)) & 0xFF) as u8)
                .collect();
            let mut f = vfs.create(&name).unwrap();
            f.append(&data).unwrap();
            f.sync().unwrap();
            files.push(Arc::from(vfs.open_read(&name).unwrap()));
            blobs.push(data);
        }

        assert!(files[0].read_many_files(&[]).unwrap().is_empty());
        assert_eq!(
            files[0]
                .read_many_files(&[(Arc::clone(&files[2]), 100, 250)])
                .unwrap(),
            vec![blobs[2][100..350].to_vec()]
        );

        let mut reqs: Vec<(Arc<dyn VfsReadFile>, u64, usize)> = (0..32)
            .map(|i| {
                let fidx = i % files.len();
                let off = ((i * 1993) % 60_000) as u64;
                let len = 33 + (i * 131) % 2048;
                (Arc::clone(&files[fidx]), off, len)
            })
            .collect();
        // Edge cases across distinct files: zero-len, straddling EOF, past EOF.
        reqs.push((Arc::clone(&files[1]), 128, 0));
        reqs.push((Arc::clone(&files[2]), blobs[2].len() as u64 - 8, 32));
        reqs.push((Arc::clone(&files[3]), blobs[3].len() as u64 + 64, 16));

        let expected: Vec<Vec<u8>> = reqs
            .iter()
            .map(|(f, off, len)| f.read_at(*off, *len).unwrap())
            .collect();
        assert_eq!(files[0].read_many_files(&reqs).unwrap(), expected);

        let handles: Vec<_> = (0..8)
            .map(|_| {
                let driver = Arc::clone(&files[0]);
                let reqs = reqs.clone();
                let expected = expected.clone();
                std::thread::spawn(move || {
                    for _ in 0..20 {
                        assert_eq!(driver.read_many_files(&reqs).unwrap(), expected);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_only_overlay_vfs_never_mutates_chmod_a_w_dir() {
        use std::os::unix::fs::PermissionsExt;

        let dir = fresh_root("ro-overlay");
        {
            let vfs = StdVfs::new(&dir).unwrap();
            let mut f = vfs.create("base.dat").unwrap();
            f.append(b"hello-world").unwrap();
            f.sync().unwrap();
            vfs.sync_dir().unwrap();
        }

        // Remove all write bits from file and directory.
        let file_path = dir.join("base.dat");
        fs::set_permissions(&file_path, fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();

        let before_bytes = fs::read(&file_path).unwrap();
        let before_mtime = fs::metadata(&file_path).unwrap().modified().unwrap();

        let base: Arc<dyn Vfs> = Arc::new(StdVfs::open_read_only(&dir).unwrap());
        let overlay = ReadOnlyOverlayVfs::new(
            base,
            rizzdb_core::MemoryManager::unlimited(),
            rizzdb_core::MemoryClass::MaintenanceRecovery,
        );

        // Exclusive lock stays strictly in memory (never touches LOCK on disk).
        let lock = overlay.lock().unwrap();
        assert!(matches!(overlay.lock(), Err(Error::DatabaseLocked { .. })));

        // Unmodified read forwards straight to backing VFS.
        assert_eq!(
            overlay.open_read("base.dat").unwrap().read_all().unwrap(),
            b"hello-world"
        );

        // Copy-on-write open + append stays in memory.
        let mut ow = overlay.open("base.dat").unwrap();
        ow.append(b"-overlay").unwrap();
        ow.sync().unwrap();
        assert_eq!(
            overlay.open_read("base.dat").unwrap().read_all().unwrap(),
            b"hello-world-overlay"
        );

        // Create, preallocate, rename, remove, and sync_dir all stay in memory.
        let mut pre = overlay.create_preallocated("pre.wal", 16).unwrap();
        pre.append(b"abc").unwrap();
        assert_eq!(pre.len().unwrap(), 16);
        assert_eq!(&pre.read_at(0, 5).unwrap(), b"abc\0\0");
        overlay.rename("pre.wal", "renamed.wal").unwrap();
        assert!(!overlay.exists("pre.wal").unwrap());
        assert!(overlay.exists("renamed.wal").unwrap());
        overlay.remove("base.dat").unwrap();
        assert!(!overlay.exists("base.dat").unwrap());
        assert_eq!(overlay.list().unwrap(), vec!["renamed.wal".to_owned()]);
        overlay.sync_dir().unwrap();
        drop(lock);

        // Backing directory is byte-for-byte unchanged and contains no LOCK or overlay files.
        let mut disk_entries: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        disk_entries.sort();
        assert_eq!(disk_entries, vec!["base.dat".to_owned()]);
        assert_eq!(fs::read(&file_path).unwrap(), before_bytes);
        assert_eq!(
            fs::metadata(&file_path).unwrap().modified().unwrap(),
            before_mtime
        );

        // Restore write permissions before cleanup.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&file_path, fs::Permissions::from_mode(0o644)).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_only_overlay_vfs_meters_buffers_and_releases_on_drop() {
        let base: Arc<dyn Vfs> = Arc::new(crate::sim::SimVfs::new(4501));
        {
            let mut f = base.create("a.dat").unwrap();
            f.append(&[7u8; 100]).unwrap();
            f.sync().unwrap();
        }
        let mem = rizzdb_core::MemoryManager::new(1 << 20);
        {
            let overlay = ReadOnlyOverlayVfs::new(
                Arc::clone(&base),
                Arc::clone(&mem),
                rizzdb_core::MemoryClass::MaintenanceRecovery,
            );
            // Unmodified read does not copy into overlay.
            assert_eq!(overlay.open_read("a.dat").unwrap().len().unwrap(), 100);
            assert_eq!(mem.used(rizzdb_core::MemoryClass::MaintenanceRecovery), 0);

            // CoW open + append meters actual backing capacity (>= len) automatically via
            // `AccountingBuf`.
            let mut f = overlay.open("a.dat").unwrap();
            assert_eq!(mem.used(rizzdb_core::MemoryClass::MaintenanceRecovery), 100);
            f.append(&[9u8; 50]).unwrap();
            let after_append = mem.used(rizzdb_core::MemoryClass::MaintenanceRecovery);
            assert!(
                after_append >= 150,
                "AccountingBuf must account actual backing capacity >= 150, got {after_append}"
            );

            // Preallocated file meters full length.
            let mut p = overlay.create_preallocated("p.wal", 200).unwrap();
            assert_eq!(
                mem.used(rizzdb_core::MemoryClass::MaintenanceRecovery),
                after_append + 200
            );
            p.append(&[1u8; 20]).unwrap();
            assert_eq!(
                mem.used(rizzdb_core::MemoryClass::MaintenanceRecovery),
                after_append + 200
            );

            // Removing an open file keeps it metered until handle drops.
            overlay.remove("a.dat").unwrap();
            assert_eq!(
                mem.used(rizzdb_core::MemoryClass::MaintenanceRecovery),
                after_append + 200
            );
            drop(f);
            assert_eq!(mem.used(rizzdb_core::MemoryClass::MaintenanceRecovery), 200);
            drop(p);
        }
        assert_eq!(mem.used(rizzdb_core::MemoryClass::MaintenanceRecovery), 0);
        assert_eq!(mem.total_used(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn read_pool_worker_panic_returns_error_without_deadlock() {
        struct PanicReadFile;
        impl VfsReadFile for PanicReadFile {
            fn len(&self) -> Result<u64> {
                Ok(64)
            }
            fn read_at(&self, _offset: u64, _len: usize) -> Result<Vec<u8>> {
                panic!("simulated pread worker panic");
            }
        }
        struct OkReadFile;
        impl VfsReadFile for OkReadFile {
            fn len(&self) -> Result<u64> {
                Ok(4)
            }
            fn read_at(&self, _offset: u64, _len: usize) -> Result<Vec<u8>> {
                Ok(vec![1, 2, 3, 4])
            }
        }

        let pool = ReadPool::new();
        let mut reqs: Vec<(Arc<dyn VfsReadFile>, u64, usize)> = Vec::new();
        for _ in 0..8 {
            reqs.push((Arc::new(PanicReadFile), 0, 16));
        }
        let err = pool
            .execute_work(ReadWork::MultiFile { requests: reqs })
            .unwrap_err();
        assert!(
            matches!(&err, Error::Io(io) if io.op == "pread"),
            "expected Io error from panicking worker, got {err:?}"
        );

        // Pool workers must still be alive and serve subsequent batches cleanly.
        let ok_reqs: Vec<(Arc<dyn VfsReadFile>, u64, usize)> =
            (0..8).map(|_| (Arc::new(OkReadFile) as _, 0, 4)).collect();
        let out = pool
            .execute_work(ReadWork::MultiFile { requests: ok_reqs })
            .unwrap();
        assert_eq!(out.len(), 8);
        assert!(out.iter().all(|b| b == &[1, 2, 3, 4]));
    }
}
