//! A start-up read-ahead of the files the database's open reads whole (the demo binary's own
//! deployment concern, not the engine's).
//!
//! The deployed instance reads its pre-seeded database from the container image, where a
//! file read is slow and latency-bound (the open of the 1M image: ~0.3 s on a local disk,
//! ~2 s deployed, 5-17 s on a host that has not cached the image yet). The open reads its
//! run metadata, then each bitmap index file, then each full-text index file, one read at a
//! time. [`start`] reads the index files on a few threads in parallel from the moment the
//! process starts, so the open finds them in the page cache. Errors are ignored: the open
//! reads every byte itself and reports any failure.

#![allow(clippy::disallowed_methods)] // the image's files read ahead, not database storage I/O (ADR-0011)

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

/// Bytes a thread reads at once (a range of a file).
const RANGE: u64 = 4 << 20;

/// Threads reading ahead.
const THREADS: usize = 4;

/// The ranges of the files in `dir` that the open reads whole: bitmap index files (`.idx` and
/// `.jbm`), largest files first. Full-text index files (`.fts`, format v3) are opened lazily on
/// demand and are intentionally not read whole into the page cache.
pub fn ranges(dir: &Path) -> Vec<(PathBuf, u64, u64)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(PathBuf, u64)> = entries
        .filter_map(|e| {
            let e = e.ok()?;
            let path = e.path();
            let ext = path.extension()?.to_str()?;
            if ext != "idx" && ext != "jbm" {
                return None;
            }
            Some((path, e.metadata().ok()?.len()))
        })
        .collect();
    files.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut out = Vec::new();
    for (path, len) in files {
        let mut at = 0;
        while at < len {
            let n = RANGE.min(len - at);
            out.push((path.clone(), at, n));
            at += n;
        }
    }
    out
}

/// Starts reading ahead the files of [`ranges`] on `THREADS` threads; the handles finish
/// when every range was read (joining them is optional).
pub fn start(dir: &Path) -> Vec<JoinHandle<u64>> {
    let mut queue = ranges(dir);
    queue.reverse(); // popped from the end: the largest file's first range first
    let queue = Arc::new(Mutex::new(queue));
    (0..THREADS)
        .map(|_| {
            let queue = Arc::clone(&queue);
            std::thread::spawn(move || {
                let mut buf = vec![0u8; 1 << 20];
                let mut read = 0;
                loop {
                    let next = queue.lock().map(|mut q| q.pop()).unwrap_or(None);
                    let Some((path, at, n)) = next else {
                        return read;
                    };
                    read += read_range(&path, at, n, &mut buf).unwrap_or(0);
                }
            })
        })
        .collect()
}

/// Reads `n` bytes of `path` from `at` into `buf` (discarded); the bytes read.
fn read_range(path: &Path, at: u64, n: u64, buf: &mut [u8]) -> std::io::Result<u64> {
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(at))?;
    let mut left = n;
    while left > 0 {
        let want = usize::try_from(left.min(buf.len() as u64)).unwrap_or(buf.len());
        let got = f.read(&mut buf[..want])?;
        if got == 0 {
            break;
        }
        left -= got as u64;
    }
    Ok(n - left)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bitmap index files are covered whole, in ranges, largest first; lazy `.fts` files,
    /// run files, and a missing directory are not read.
    #[test]
    fn ranges_cover_the_index_files_and_start_reads_them() {
        let dir = tempfile::tempdir().expect("tempdir");
        let big = RANGE as usize * 2 + 5;
        std::fs::write(dir.path().join("a.idx"), vec![1u8; 100]).expect("write");
        std::fs::write(dir.path().join("b.idx"), vec![2u8; big]).expect("write");
        std::fs::write(dir.path().join("fts-1.fts"), vec![4u8; 500]).expect("write");
        std::fs::write(dir.path().join("x.run"), vec![3u8; 50]).expect("write");
        let r = ranges(dir.path());
        let names: Vec<String> = r
            .iter()
            .map(|(p, at, n)| format!("{} {at} {n}", p.file_name().unwrap().to_string_lossy()))
            .collect();
        assert_eq!(
            names,
            [
                format!("b.idx 0 {RANGE}"),
                format!("b.idx {RANGE} {RANGE}"),
                format!("b.idx {} 5", 2 * RANGE),
                "a.idx 0 100".to_owned(),
            ]
        );
        let read: u64 = start(dir.path())
            .into_iter()
            .map(|h| h.join().expect("a prefetch thread"))
            .sum();
        assert_eq!(read, big as u64 + 100);
        assert!(ranges(&dir.path().join("missing")).is_empty());
    }
}
