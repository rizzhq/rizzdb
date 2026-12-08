//! A file system wrapper that acts on the engine's read-ahead hints with parallel reads (the
//! demo binary's own deployment concern, not the engine's).
//!
//! The deployed instance reads its pre-seeded database from the container image, where each
//! read waits on the disk (~0.4-0.9 ms) and the engine's reads of one query run one at a time.
//! The engine says which ranges a scan or a fetch will read next
//! ([`VfsReadFile::will_need`]); the standard file system passes that to the kernel, which on
//! the deployed disk reads them only partly ahead. [`ReadAheadVfs`] instead queues each hinted
//! range to a few threads of its own that read it (and drop the bytes), so several reads are
//! in flight and the engine's own read finds the range in the page cache. Nothing a read
//! returns changes; a full queue drops the hint to the inner file's.

// The demo binary's own threads (as `prefetch`'s), not engine work (ADR-0011 binds the engine).
#![allow(clippy::disallowed_methods)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};

use rizzdb::Result;
use rizzdb::vfs::{Vfs, VfsFile, VfsLock, VfsReadFile};

/// Threads reading hinted ranges.
pub const THREADS: usize = 8;

/// Hinted ranges waiting for a thread; past it a hint goes to the inner file.
const QUEUE: usize = 256;

/// Bytes a thread reads at once.
const STEP: usize = 256 * 1024;

type Job = (Arc<dyn VfsReadFile>, u64, u64);

/// Counts of the hints served.
#[derive(Debug, Default)]
pub struct Stats {
    /// Ranges queued to the threads.
    pub queued: AtomicU64,
    /// Ranges the threads read.
    pub read: AtomicU64,
    /// Hints passed to the inner file (the queue was full).
    pub passed: AtomicU64,
}

/// A [`Vfs`] over `inner` whose read handles serve [`VfsReadFile::will_need`] with reads on
/// [`THREADS`] threads.
pub struct ReadAheadVfs {
    inner: Arc<dyn Vfs>,
    tx: SyncSender<Job>,
    stats: Arc<Stats>,
}

impl ReadAheadVfs {
    /// Wraps `inner` and starts the reading threads (they end when the last handle is dropped).
    pub fn new(inner: Arc<dyn Vfs>) -> Self {
        let (tx, rx) = sync_channel::<Job>(QUEUE);
        let rx = Arc::new(Mutex::new(rx));
        let stats = Arc::new(Stats::default());
        for i in 0..THREADS {
            let rx = Arc::clone(&rx);
            let stats = Arc::clone(&stats);
            std::thread::Builder::new()
                .name(format!("readahead-{i}"))
                .spawn(move || serve(&rx, &stats))
                .expect("spawn a read-ahead thread");
        }
        Self { inner, tx, stats }
    }

    /// The counts of the hints served so far.
    pub fn stats(&self) -> Arc<Stats> {
        Arc::clone(&self.stats)
    }
}

fn serve(rx: &Mutex<Receiver<Job>>, stats: &Stats) {
    let mut buf = vec![0u8; STEP];
    loop {
        let job = {
            let rx = rx.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            rx.recv()
        };
        let Ok((file, offset, len)) = job else {
            return; // every sender dropped
        };
        let end = offset.saturating_add(len);
        let mut at = offset;
        while at < end {
            let n = usize::try_from(end - at).map_or(STEP, |n| n.min(STEP));
            match file.read_into(at, &mut buf[..n]) {
                Ok(0) | Err(_) => break, // past the end or an error: the engine's read reports it
                Ok(got) => at += got as u64,
            }
        }
        stats.read.fetch_add(1, Ordering::Relaxed);
    }
}

/// A read handle whose hints are read ahead by the [`ReadAheadVfs`] threads.
struct ReadAheadFile {
    inner: Arc<dyn VfsReadFile>,
    tx: SyncSender<Job>,
    stats: Arc<Stats>,
}

impl VfsReadFile for ReadAheadFile {
    fn len(&self) -> Result<u64> {
        self.inner.len()
    }

    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.inner.read_at(offset, len)
    }

    fn read_into(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        self.inner.read_into(offset, buf)
    }

    fn supports_parallel_reads(&self) -> bool {
        self.inner.supports_parallel_reads()
    }

    fn read_many(&self, ranges: &[(u64, usize)]) -> Result<Vec<Vec<u8>>> {
        self.inner.read_many(ranges)
    }

    fn read_many_files(
        &self,
        requests: &[(Arc<dyn VfsReadFile>, u64, usize)],
    ) -> Result<Vec<Vec<u8>>> {
        self.inner.read_many_files(requests)
    }

    fn will_need(&self, offset: u64, len: u64) {
        match self.tx.try_send((Arc::clone(&self.inner), offset, len)) {
            Ok(()) => {
                self.stats.queued.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.stats.passed.fetch_add(1, Ordering::Relaxed);
                self.inner.will_need(offset, len);
            }
        }
    }
}

impl Vfs for ReadAheadVfs {
    fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        self.inner.create(name)
    }

    fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        self.inner.open(name)
    }

    fn create_preallocated(&self, name: &str, len: u64) -> Result<Box<dyn VfsFile>> {
        self.inner.create_preallocated(name, len)
    }

    fn open_read(&self, name: &str) -> Result<Box<dyn VfsReadFile>> {
        Ok(Box::new(ReadAheadFile {
            inner: Arc::from(self.inner.open_read(name)?),
            tx: self.tx.clone(),
            stats: Arc::clone(&self.stats),
        }))
    }

    fn list(&self) -> Result<Vec<String>> {
        self.inner.list()
    }

    fn list_other(&self) -> Result<Vec<String>> {
        self.inner.list_other()
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.inner.rename(from, to)
    }

    fn remove(&self, name: &str) -> Result<()> {
        self.inner.remove(name)
    }

    fn sync_dir(&self) -> Result<()> {
        self.inner.sync_dir()
    }

    fn prefers_preallocation(&self) -> bool {
        self.inner.prefers_preallocation()
    }

    fn random_u64(&self) -> u64 {
        self.inner.random_u64()
    }

    fn lock(&self) -> Result<Box<dyn VfsLock>> {
        self.inner.lock()
    }

    fn exists(&self, name: &str) -> Result<bool> {
        self.inner.exists(name)
    }

    fn export(&self, name: &str, len: u64, dest: &dyn Vfs, to: &str) -> Result<u64> {
        self.inner.export(name, len, dest, to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rizzdb::vfs::StdVfs;

    #[test]
    fn hints_are_read_by_the_threads_and_reads_are_unchanged() {
        let dir = tempfile::tempdir().expect("tempdir");
        let inner: Arc<dyn Vfs> = Arc::new(StdVfs::new(dir.path()).expect("vfs"));
        let data: Vec<u8> = (0..1_000_000u32).map(|i| (i % 251) as u8).collect();
        {
            let mut f = inner.create("f").expect("create");
            f.append(&data).expect("append");
            f.sync().expect("sync");
        }
        let vfs = ReadAheadVfs::new(inner);
        let stats = vfs.stats();
        let f = vfs.open_read("f").expect("open_read");
        for i in 0..10u64 {
            f.will_need(i * 100_000, 100_000);
        }
        f.will_need(2_000_000, 10); // past the end: read as nothing
        let t = std::time::Instant::now();
        while stats.read.load(Ordering::Relaxed) < 11 {
            assert!(t.elapsed().as_secs() < 30, "the hints were not read");
            std::thread::yield_now();
        }
        assert_eq!(stats.queued.load(Ordering::Relaxed), 11);
        assert_eq!(stats.passed.load(Ordering::Relaxed), 0);
        assert_eq!(
            f.read_at(123_456, 1_000).expect("read"),
            &data[123_456..124_456]
        );
        assert_eq!(f.read_all().expect("read_all"), data);
    }

    #[test]
    fn a_database_opens_and_answers_through_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let vfs = || -> Arc<dyn Vfs> {
            Arc::new(ReadAheadVfs::new(Arc::new(
                StdVfs::new(dir.path()).expect("vfs"),
            )))
        };
        let db = rizzdb::Database::create_with_vfs(vfs(), rizzdb::DatabaseConfig::embedded())
            .expect("create");
        db.execute("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT)")
            .expect("create table");
        for i in 0..100 {
            db.execute(&format!("INSERT INTO t VALUES ({i}, {})", i * 2))
                .expect("insert");
        }
        db.checkpoint().expect("checkpoint");
        db.close().expect("close");
        let db = rizzdb::Database::open_with_vfs(vfs(), rizzdb::DatabaseConfig::embedded())
            .expect("open");
        let sum = db
            .query("SELECT SUM(v) AS s FROM t")
            .expect("query")
            .row(0)
            .get_i64("s");
        assert_eq!(sum.expect("s"), Some(9_900));
    }
}
