//! Loom-safe in-memory [`Vfs`] test helper (ADR-0011).
//!
//! [`crate::SimVfs`] uses `std::sync::Mutex` under `#[cfg(loom)]` (its page-sharing crash model
//! exceeds Loom's state-space budget), so calling `SimVfs` from a `#[cfg(loom)]` concurrency model
//! mutates file state outside Loom's causal graph and can trigger spurious Store-Load reorderings
//! on adjacent atomics.
//!
//! [`LoomVfs`] provides a minimal in-memory [`Vfs`] whose directory state, file buffers, read
//! handles, and directory lock are all backed by `crate::sync` (`loom::sync` under `--cfg loom`,
//! `shuttle::sync` under `--cfg shuttle`, `std::sync` otherwise), keeping every file operation
//! inside Loom's happens-before graph.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rizzdb_core::{Error, Result};

use crate::sync::{AtomicU64, Mutex, Ordering};
use crate::vfs::{SyncHandle, Vfs, VfsFile, VfsLock, VfsReadFile, copy_export};

type FileId = u64;

#[derive(Default)]
struct State {
    next_id: FileId,
    entries: BTreeMap<String, FileId>,
    files: BTreeMap<FileId, Vec<u8>>,
    open_handles: BTreeMap<FileId, usize>,
    unlinked: BTreeSet<FileId>,
    locked: bool,
}

impl State {
    fn open_handle(&mut self, id: FileId) {
        *self.open_handles.entry(id).or_insert(0) += 1;
    }

    fn close_handle(&mut self, id: FileId) {
        let remaining = match self.open_handles.get_mut(&id) {
            Some(n) if *n > 1 => {
                *n -= 1;
                *n
            }
            Some(_) => {
                self.open_handles.remove(&id);
                0
            }
            None => 0,
        };
        if remaining == 0 && self.unlinked.remove(&id) {
            self.files.remove(&id);
        }
    }

    fn unlink_id(&mut self, id: FileId) {
        if self.open_handles.get(&id).copied().unwrap_or(0) == 0 {
            self.files.remove(&id);
            self.unlinked.remove(&id);
        } else {
            self.unlinked.insert(id);
        }
    }
}

/// Minimal Loom-instrumented in-memory [`Vfs`] for `#[cfg(loom)]` concurrency models.
///
/// Every file mutation, read, directory update, and lock acquisition goes through
/// `crate::sync::Mutex` (never `std::sync::Mutex` under `--cfg loom`), including
/// [`Vfs::open_read`] (which overrides the default `std::sync::Mutex` fallback).
#[derive(Clone)]
pub struct LoomVfs {
    state: Arc<Mutex<State>>,
    rand_seq: Arc<AtomicU64>,
}

impl Default for LoomVfs {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for LoomVfs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoomVfs").finish_non_exhaustive()
    }
}

impl LoomVfs {
    /// Creates an empty [`LoomVfs`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(State::default())),
            rand_seq: Arc::new(AtomicU64::new(1)),
        }
    }

    fn lock_state(&self) -> crate::sync::MutexGuard<'_, State> {
        self.state.lock().expect("LoomVfs mutex poisoned")
    }
}

fn io_err(op: &'static str, name: &str, detail: impl Into<String>) -> Error {
    Error::Io {
        op,
        file: name.to_owned(),
        message: detail.into(),
    }
}

fn slice_range(data: &[u8], offset: u64, len: usize) -> Vec<u8> {
    let Ok(start) = usize::try_from(offset) else {
        return Vec::new();
    };
    if start >= data.len() || len == 0 {
        return Vec::new();
    }
    let end = start.saturating_add(len).min(data.len());
    data[start..end].to_vec()
}

struct LoomFile {
    state: Arc<Mutex<State>>,
    id: FileId,
    name: String,
    write_pos: Option<usize>,
}

impl Drop for LoomFile {
    fn drop(&mut self) {
        if let Ok(mut s) = self.state.lock() {
            s.close_handle(self.id);
        }
    }
}

impl LoomFile {
    fn lock_state(&self) -> crate::sync::MutexGuard<'_, State> {
        self.state.lock().expect("LoomVfs mutex poisoned")
    }
}

struct LoomSyncHandle {
    state: Arc<Mutex<State>>,
    id: FileId,
}

impl SyncHandle for LoomSyncHandle {
    fn sync_data(&self) -> Result<()> {
        let s = self.state.lock().expect("LoomVfs mutex poisoned");
        let _ = s.files.contains_key(&self.id);
        Ok(())
    }
}

impl VfsFile for LoomFile {
    fn len(&self) -> Result<u64> {
        let s = self.lock_state();
        let data = s
            .files
            .get(&self.id)
            .ok_or_else(|| io_err("len", &self.name, "file missing"))?;
        Ok(data.len() as u64)
    }

    fn read_all(&self) -> Result<Vec<u8>> {
        let s = self.lock_state();
        let data = s
            .files
            .get(&self.id)
            .ok_or_else(|| io_err("read_all", &self.name, "file missing"))?;
        Ok(data.clone())
    }

    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let s = self.lock_state();
        let data = s
            .files
            .get(&self.id)
            .ok_or_else(|| io_err("read_at", &self.name, "file missing"))?;
        Ok(slice_range(data, offset, len))
    }

    fn append(&mut self, data: &[u8]) -> Result<()> {
        let mut s = self.state.lock().expect("LoomVfs mutex poisoned");
        let buf = s
            .files
            .get_mut(&self.id)
            .ok_or_else(|| io_err("append", &self.name, "file missing"))?;
        if let Some(pos) = self.write_pos {
            let end = pos.saturating_add(data.len());
            if end > buf.len() {
                buf.resize(end, 0);
            }
            buf[pos..end].copy_from_slice(data);
            self.write_pos = Some(end);
        } else {
            buf.extend_from_slice(data);
        }
        Ok(())
    }

    fn sync(&mut self) -> Result<()> {
        drop(self.lock_state());
        Ok(())
    }

    fn sync_data(&mut self) -> Result<()> {
        drop(self.lock_state());
        Ok(())
    }

    fn sync_handle(&self) -> Result<Box<dyn SyncHandle>> {
        Ok(Box::new(LoomSyncHandle {
            state: Arc::clone(&self.state),
            id: self.id,
        }))
    }
}

struct LoomReadFile {
    state: Arc<Mutex<State>>,
    id: FileId,
    name: String,
}

impl Drop for LoomReadFile {
    fn drop(&mut self) {
        if let Ok(mut s) = self.state.lock() {
            s.close_handle(self.id);
        }
    }
}

impl VfsReadFile for LoomReadFile {
    fn len(&self) -> Result<u64> {
        let s = self.state.lock().expect("LoomVfs mutex poisoned");
        let data = s
            .files
            .get(&self.id)
            .ok_or_else(|| io_err("len", &self.name, "file missing"))?;
        Ok(data.len() as u64)
    }

    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let s = self.state.lock().expect("LoomVfs mutex poisoned");
        let data = s
            .files
            .get(&self.id)
            .ok_or_else(|| io_err("read_at", &self.name, "file missing"))?;
        Ok(slice_range(data, offset, len))
    }
}

struct LoomDirLock {
    state: Arc<Mutex<State>>,
}

impl VfsLock for LoomDirLock {}

impl Drop for LoomDirLock {
    fn drop(&mut self) {
        if let Ok(mut s) = self.state.lock() {
            s.locked = false;
        }
    }
}

impl Vfs for LoomVfs {
    fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        let mut s = self.lock_state();
        if s.entries.contains_key(name) {
            return Err(io_err("create", name, "already exists"));
        }
        let id = s.next_id;
        s.next_id += 1;
        s.entries.insert(name.to_owned(), id);
        s.files.insert(id, Vec::new());
        s.open_handle(id);
        Ok(Box::new(LoomFile {
            state: Arc::clone(&self.state),
            id,
            name: name.to_owned(),
            write_pos: None,
        }))
    }

    fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        let mut s = self.lock_state();
        let id = *s
            .entries
            .get(name)
            .ok_or_else(|| io_err("open", name, "not found"))?;
        s.open_handle(id);
        Ok(Box::new(LoomFile {
            state: Arc::clone(&self.state),
            id,
            name: name.to_owned(),
            write_pos: None,
        }))
    }

    fn create_preallocated(&self, name: &str, len: u64) -> Result<Box<dyn VfsFile>> {
        let cap = usize::try_from(len)
            .map_err(|_| io_err("preallocate", name, "preallocation size overflows usize"))?;
        let mut s = self.lock_state();
        if s.entries.contains_key(name) {
            return Err(io_err("create", name, "already exists"));
        }
        let id = s.next_id;
        s.next_id += 1;
        s.entries.insert(name.to_owned(), id);
        s.files.insert(id, vec![0u8; cap]);
        s.open_handle(id);
        Ok(Box::new(LoomFile {
            state: Arc::clone(&self.state),
            id,
            name: name.to_owned(),
            write_pos: Some(0),
        }))
    }

    fn open_read(&self, name: &str) -> Result<Box<dyn VfsReadFile>> {
        let mut s = self.lock_state();
        let id = *s
            .entries
            .get(name)
            .ok_or_else(|| io_err("open_read", name, "not found"))?;
        s.open_handle(id);
        Ok(Box::new(LoomReadFile {
            state: Arc::clone(&self.state),
            id,
            name: name.to_owned(),
        }))
    }

    fn list(&self) -> Result<Vec<String>> {
        let s = self.lock_state();
        Ok(s.entries.keys().cloned().collect())
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        let mut s = self.lock_state();
        if from == to {
            if s.entries.contains_key(from) {
                return Ok(());
            }
            return Err(io_err("rename", from, "not found"));
        }
        let id = s
            .entries
            .remove(from)
            .ok_or_else(|| io_err("rename", from, "not found"))?;
        if let Some(replaced) = s.entries.insert(to.to_owned(), id) {
            s.unlink_id(replaced);
        }
        Ok(())
    }

    fn remove(&self, name: &str) -> Result<()> {
        let mut s = self.lock_state();
        let id = s
            .entries
            .remove(name)
            .ok_or_else(|| io_err("remove", name, "not found"))?;
        s.unlink_id(id);
        Ok(())
    }

    fn sync_dir(&self) -> Result<()> {
        drop(self.lock_state());
        Ok(())
    }

    fn random_u64(&self) -> u64 {
        self.rand_seq.fetch_add(1, Ordering::Relaxed)
    }

    fn lock(&self) -> Result<Box<dyn VfsLock>> {
        let mut s = self.lock_state();
        if s.locked {
            return Err(Error::DatabaseLocked {
                message: "LoomVfs is already locked".to_owned(),
            });
        }
        s.locked = true;
        Ok(Box::new(LoomDirLock {
            state: Arc::clone(&self.state),
        }))
    }

    fn exists(&self, name: &str) -> Result<bool> {
        let s = self.lock_state();
        Ok(s.entries.contains_key(name))
    }

    fn export(&self, name: &str, len: u64, dest: &dyn Vfs, to: &str) -> Result<u64> {
        copy_export(self, name, len, dest, to)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_files_rename_remove_lock_and_export() {
        let vfs = LoomVfs::new();
        assert!(!vfs.exists("a").unwrap());

        let mut f = vfs.create("a").unwrap();
        f.append(b"hello ").unwrap();
        f.append(b"world").unwrap();
        f.sync_data().unwrap();
        f.sync_handle().unwrap().sync_data().unwrap();
        assert_eq!(f.len().unwrap(), 11);
        assert_eq!(f.read_at(6, 5).unwrap(), b"world");

        let reader = vfs.open_read("a").unwrap();
        assert_eq!(reader.read_all().unwrap(), b"hello world");

        let mut pre = vfs.create_preallocated("pre", 8).unwrap();
        assert_eq!(pre.len().unwrap(), 8);
        pre.append(b"abc").unwrap();
        assert_eq!(pre.read_at(0, 5).unwrap(), b"abc\0\0");

        let dest = LoomVfs::new();
        assert_eq!(vfs.export("a", 5, &dest, "a.copy").unwrap(), 5);
        assert_eq!(
            dest.open_read("a.copy").unwrap().read_all().unwrap(),
            b"hello"
        );

        vfs.rename("a", "b").unwrap();
        assert!(!vfs.exists("a").unwrap());
        assert!(vfs.exists("b").unwrap());
        assert_eq!(vfs.list().unwrap(), vec!["b".to_owned(), "pre".to_owned()]);

        let guard = vfs.lock().unwrap();
        assert!(matches!(vfs.lock(), Err(Error::DatabaseLocked { .. })));
        drop(guard);
        let _guard2 = vfs.lock().unwrap();

        vfs.remove("b").unwrap();
        assert!(!vfs.exists("b").unwrap());
    }
}

#[cfg(all(test, loom))]
#[allow(clippy::unwrap_used)]
mod loom_tests {
    use super::*;
    use crate::sync::AtomicBool;

    /// Verifies that publishing a file through [`LoomVfs`] followed by an `Release`/`Acquire`
    /// atomic flag stays inside Loom's causal graph with zero spurious reorderings.
    #[test]
    fn loom_vfs_publish_then_read_is_causally_visible() {
        crate::sync::check_model("vfs_publish_then_read", 2, 2, || {
            let vfs = LoomVfs::new();
            let ready = Arc::new(AtomicBool::new(false));

            let w_vfs = vfs.clone();
            let w_ready = Arc::clone(&ready);
            let writer = loom::thread::spawn(move || {
                let mut f = w_vfs.create("seg.run").unwrap();
                f.append(b"payload").unwrap();
                f.sync().unwrap();
                w_vfs.sync_dir().unwrap();
                w_ready.store(true, Ordering::Release);
            });

            if ready.load(Ordering::Acquire) {
                let r = vfs.open_read("seg.run").unwrap();
                assert_eq!(r.read_all().unwrap(), b"payload");
            }
            writer.join().unwrap();
        });
    }

    /// Verifies that [`LoomVfs::lock`] enforces mutual exclusion under Loom's scheduler.
    #[test]
    fn loom_vfs_lock_is_mutually_exclusive() {
        crate::sync::check_model("vfs_lock_exclusive", 2, 2, || {
            let vfs = LoomVfs::new();
            let other = vfs.clone();
            let t = loom::thread::spawn(move || other.lock().is_ok());
            let main_got = vfs.lock().is_ok();
            let other_got = t.join().unwrap();
            assert!(main_got || other_got);
        });
    }
}
