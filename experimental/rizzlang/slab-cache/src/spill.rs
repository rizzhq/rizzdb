//! Cooperative spilling external-sort operator built purely on `WorkSlab`s (Track 1 H1.3).
//!
//! Demonstrates the RizzLang `Reserve -> Spend` + `Cache <-> Query -> Spill` memory lifecycle:
//! 1. Buffers `(key: u64, value: u64)` rows (16 B each = 8,192 rows per 128 KiB `WorkSlab`)
//!    directly inside physical slabs — zero per-row heap allocation!
//! 2. When the current slab fills, tries `arb.try_claim_work_slab()`.
//! 3. On `OutOfMemory`, first asks `SlabCache` to yield physical slabs via pull-based
//!    `reserve_work_pressure` + `cache.shrink_to_watermark()`.
//! 4. If physical RAM is still full (e.g., dataset > total engine RAM, or concurrent queries
//!    and write buffers occupy the budget), sorts the in-memory `WorkSlab`s and spills one
//!    sorted run to a temporary file, then reuses its existing `WorkSlab`s with zero OOM!
#![allow(clippy::disallowed_methods)]

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;

use crate::arbitrator::{MemoryArbitrator, OutOfMemory, WorkSlab};
use crate::cache::SlabCache;

const ROW_BYTES: usize = 16; // (u64 key, u64 value) little-endian

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpillSortStats {
    pub rows_ingested: u64,
    pub rows_emitted: u64,
    pub spill_runs: u64,
    pub spilled_bytes: u64,
    pub peak_work_slabs: usize,
    pub cache_shrinks_triggered: u64,
}

struct SlabRun {
    slab: WorkSlab,
    len_rows: usize,
}

impl SlabRun {
    fn new(slab: WorkSlab) -> Self {
        Self { slab, len_rows: 0 }
    }

    #[inline]
    fn cap_rows(&self) -> usize {
        self.slab.len() / ROW_BYTES
    }

    #[inline]
    fn is_full(&self) -> bool {
        self.len_rows >= self.cap_rows()
    }

    #[inline]
    fn push(&mut self, key: u64, val: u64) {
        let off = self.len_rows * ROW_BYTES;
        let dst = &mut self.slab.as_mut_slice()[off..off + ROW_BYTES];
        dst[0..8].copy_from_slice(&key.to_le_bytes());
        dst[8..16].copy_from_slice(&val.to_le_bytes());
        self.len_rows += 1;
    }

    #[inline]
    fn get(&self, idx: usize) -> (u64, u64) {
        let off = idx * ROW_BYTES;
        let src = &self.slab.as_slice()[off..off + ROW_BYTES];
        let k = u64::from_le_bytes(src[0..8].try_into().expect("8B"));
        let v = u64::from_le_bytes(src[8..16].try_into().expect("8B"));
        (k, v)
    }

    #[inline]
    fn set(&mut self, idx: usize, key: u64, val: u64) {
        let off = idx * ROW_BYTES;
        let dst = &mut self.slab.as_mut_slice()[off..off + ROW_BYTES];
        dst[0..8].copy_from_slice(&key.to_le_bytes());
        dst[8..16].copy_from_slice(&val.to_le_bytes());
    }

    /// In-place heapsort directly inside the 128 KiB `WorkSlab` — ZERO heap allocation!
    fn sort_in_place(&mut self) {
        let n = self.len_rows;
        if n <= 1 {
            return;
        }
        // Build max-heap.
        for start in (0..n / 2).rev() {
            self.sift_down(start, n);
        }
        // Extract max to tail.
        for end in (1..n).rev() {
            let a = self.get(0);
            let b = self.get(end);
            self.set(0, b.0, b.1);
            self.set(end, a.0, a.1);
            self.sift_down(0, end);
        }
    }

    fn sift_down(&mut self, mut root: usize, end: usize) {
        loop {
            let left = root * 2 + 1;
            if left >= end {
                break;
            }
            let mut swap_idx = root;
            let mut swap_val = self.get(root);
            let left_val = self.get(left);
            if left_val > swap_val {
                swap_idx = left;
                swap_val = left_val;
            }
            let right = left + 1;
            if right < end {
                let right_val = self.get(right);
                if right_val > swap_val {
                    swap_idx = right;
                }
            }
            if swap_idx == root {
                break;
            }
            let r = self.get(root);
            let s = self.get(swap_idx);
            self.set(root, s.0, s.1);
            self.set(swap_idx, r.0, r.1);
            root = swap_idx;
        }
    }
}

/// Bounded-memory cooperative spilling external sorter over `WorkSlab`s.
pub struct SpillingSorter {
    arb: Arc<MemoryArbitrator>,
    cache: Arc<SlabCache>,
    spill_dir: PathBuf,
    max_query_slabs: usize,
    slabs: Vec<SlabRun>,
    spill_files: Vec<PathBuf>,
    stats: SpillSortStats,
}

impl SpillingSorter {
    pub fn new(
        arb: Arc<MemoryArbitrator>,
        cache: Arc<SlabCache>,
        spill_dir: PathBuf,
        max_query_slabs: usize,
    ) -> Self {
        Self {
            arb,
            cache,
            spill_dir,
            max_query_slabs: max_query_slabs.max(1),
            slabs: Vec::new(),
            spill_files: Vec::new(),
            stats: SpillSortStats::default(),
        }
    }

    fn try_acquire_slab(&mut self) -> Result<WorkSlab, OutOfMemory> {
        if self.slabs.len() >= self.max_query_slabs {
            return Err(OutOfMemory);
        }
        if let Ok(ws) = self.arb.try_claim_work_slab() {
            return Ok(ws);
        }
        // Pull-based handover: ask SlabCache to shrink down by 4 slabs *outside* any lock.
        let ask_bytes = (4 * self.arb.slab_bytes()) as u64;
        let pressure = self.arb.reserve_work_pressure(ask_bytes);
        self.cache.shrink_to_watermark();
        drop(pressure);
        self.stats.cache_shrinks_triggered += 1;
        self.arb.try_claim_work_slab()
    }

    fn spill_all_in_memory(&mut self) -> io::Result<()> {
        if self.slabs.is_empty() {
            return Ok(());
        }
        for run in &mut self.slabs {
            run.sort_in_place();
        }

        let path = self
            .spill_dir
            .join(format!("spill_run_{}.bin", self.spill_files.len()));
        let file = File::create(&path)?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);

        // K-way merge all resident slabs directly into one sorted spill file.
        let mut heap: BinaryHeap<Reverse<(u64, u64, usize, usize)>> = BinaryHeap::new();
        for (s_idx, run) in self.slabs.iter().enumerate() {
            if run.len_rows > 0 {
                let (k, v) = run.get(0);
                heap.push(Reverse((k, v, s_idx, 0)));
            }
        }
        let mut written_bytes = 0u64;
        while let Some(Reverse((k, v, s_idx, r_idx))) = heap.pop() {
            writer.write_all(&k.to_le_bytes())?;
            writer.write_all(&v.to_le_bytes())?;
            written_bytes += ROW_BYTES as u64;
            let next = r_idx + 1;
            if next < self.slabs[s_idx].len_rows {
                let (nk, nv) = self.slabs[s_idx].get(next);
                heap.push(Reverse((nk, nv, s_idx, next)));
            }
        }
        writer.flush()?;

        self.spill_files.push(path);
        self.stats.spill_runs += 1;
        self.stats.spilled_bytes += written_bytes;

        // Reuse the first slab in-place and release all other slabs back to the arbitrator!
        self.slabs.truncate(1);
        self.slabs[0].len_rows = 0;
        Ok(())
    }

    pub fn push(&mut self, key: u64, val: u64) -> io::Result<()> {
        let need_new = self.slabs.last().is_none_or(SlabRun::is_full);
        if need_new {
            match self.try_acquire_slab() {
                Ok(ws) => {
                    self.slabs.push(SlabRun::new(ws));
                    self.stats.peak_work_slabs = self.stats.peak_work_slabs.max(self.slabs.len());
                }
                Err(OutOfMemory) => {
                    if self.slabs.is_empty() {
                        return Err(io::Error::new(
                            io::ErrorKind::OutOfMemory,
                            "cannot acquire even 1 WorkSlab",
                        ));
                    }
                    self.spill_all_in_memory()?;
                }
            }
        }
        self.slabs.last_mut().expect("slab present").push(key, val);
        self.stats.rows_ingested += 1;
        Ok(())
    }

    /// Finalizes the external sort, streaming every `(key, val)` in strictly non-decreasing
    /// key order into `on_row`, and cleans up all spill files and `WorkSlab`s.
    pub fn finish(mut self, mut on_row: impl FnMut(u64, u64)) -> io::Result<SpillSortStats> {
        for run in &mut self.slabs {
            run.sort_in_place();
        }

        // Open bounded streaming readers for every spilled run.
        let mut readers: Vec<BufReader<File>> = Vec::with_capacity(self.spill_files.len());
        for p in &self.spill_files {
            readers.push(BufReader::with_capacity(16 * 1024, File::open(p)?));
        }

        // Source IDs: 0..slabs.len() = in-memory slabs; slabs.len().. = disk spill runs.
        let mem_count = self.slabs.len();
        let mut heap: BinaryHeap<Reverse<(u64, u64, usize, usize)>> = BinaryHeap::new();

        for (i, run) in self.slabs.iter().enumerate() {
            if run.len_rows > 0 {
                let (k, v) = run.get(0);
                heap.push(Reverse((k, v, i, 0)));
            }
        }
        let mut row_buf = [0u8; ROW_BYTES];
        for (f_idx, reader) in readers.iter_mut().enumerate() {
            if read_row(reader, &mut row_buf)? {
                let k = u64::from_le_bytes(row_buf[0..8].try_into().expect("8B"));
                let v = u64::from_le_bytes(row_buf[8..16].try_into().expect("8B"));
                heap.push(Reverse((k, v, mem_count + f_idx, 0)));
            }
        }

        while let Some(Reverse((k, v, src, idx))) = heap.pop() {
            on_row(k, v);
            self.stats.rows_emitted += 1;
            if src < mem_count {
                let next = idx + 1;
                if next < self.slabs[src].len_rows {
                    let (nk, nv) = self.slabs[src].get(next);
                    heap.push(Reverse((nk, nv, src, next)));
                }
            } else {
                let f_idx = src - mem_count;
                if read_row(&mut readers[f_idx], &mut row_buf)? {
                    let nk = u64::from_le_bytes(row_buf[0..8].try_into().expect("8B"));
                    let nv = u64::from_le_bytes(row_buf[8..16].try_into().expect("8B"));
                    heap.push(Reverse((nk, nv, src, 0)));
                }
            }
        }

        drop(readers);
        for p in self.spill_files.drain(..) {
            let _ = std::fs::remove_file(p);
        }
        self.slabs.clear();
        Ok(self.stats)
    }
}

fn read_row(r: &mut BufReader<File>, buf: &mut [u8; ROW_BYTES]) -> io::Result<bool> {
    match r.read_exact(buf) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e),
    }
}
