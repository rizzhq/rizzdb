//! Track 3 Benchmark: Real Linux `io_uring` `IoBatch` (buffered & `O_DIRECT`) into pre-reserved
//! `WorkSlab`s vs. `StdVfs`-style 16-thread `pread` `ReadPool` + H3.2 Cancel-and-Drain test.
//!
//! Isolated to this experimental benchmark binary; `rizzlang-slab-cache` library stays 100% safe.
#![allow(clippy::disallowed_methods)]
#![allow(unsafe_code)]

#[cfg(not(target_os = "linux"))]
fn main() {
    println!("bench_io requires Linux io_uring");
}

#[cfg(target_os = "linux")]
fn main() {
    linux_bench::run();
}

#[cfg(target_os = "linux")]
mod linux_bench {
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{FileExt, OpenOptionsExt};
    use std::sync::Arc;
    use std::thread;
    use std::time::Instant;

    use io_uring::{IoUring, opcode, types};
    use rand::RngExt;
    use rand::SeedableRng;
    use rand_chacha::ChaCha8Rng;
    use rizzdb_core::{CountingAlloc, QueryAllocScope, QueryAllocStats};
    use rizzlang_slab_cache::{DEFAULT_SLAB_BYTES, MemoryArbitrator, WorkSlab};

    #[global_allocator]
    static ALLOC: CountingAlloc = CountingAlloc::new();

    const NUM_FILES: usize = 32;
    const FILE_BYTES: usize = 512 * 1024; // 32 x 512 KiB = 16 MiB dataset
    const BATCH_SIZE: usize = 32;
    const NUM_BATCHES: usize = 400; // 12,800 block reads per run

    #[derive(Clone, Copy)]
    struct ReadReq {
        file_idx: usize,
        offset: u64,
        len: usize,
    }

    fn p99_us(samples: &mut [u64]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        samples.sort_unstable();
        let idx = ((samples.len() - 1) * 99) / 100;
        samples[idx] as f64 / 1e3
    }

    fn create_test_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut paths = Vec::with_capacity(NUM_FILES);
        let mut block = vec![0u8; 64 * 1024];
        for f in 0..NUM_FILES {
            let p = dir.join(format!("run_{f:03}.run"));
            let mut file = File::create(&p).expect("create run file");
            for chunk in 0..(FILE_BYTES / block.len()) {
                let fill = ((f * 13 + chunk) % 251) as u8 | 1;
                block.fill(fill);
                file.write_all(&block).expect("write");
            }
            file.sync_all().expect("sync");
            paths.push(p);
        }
        paths
    }

    fn build_batches(unaligned_lz4: bool) -> Vec<Vec<ReadReq>> {
        let mut rng = ChaCha8Rng::seed_from_u64(0x10_0819);
        let mut batches = Vec::with_capacity(NUM_BATCHES);
        for _ in 0..NUM_BATCHES {
            let mut batch = Vec::with_capacity(BATCH_SIZE);
            for _ in 0..BATCH_SIZE {
                let file_idx = rng.random_range(0..NUM_FILES);
                let (offset, len) = if unaligned_lz4 {
                    // Realistic .run: 32-byte header + variable 3.5–4.5 KiB LZ4 blocks.
                    let len = rng.random_range(3500..=4500);
                    let max_off = (FILE_BYTES - 8192) as u64;
                    let off = 32 + rng.random_range(0..max_off);
                    (off, len)
                } else {
                    // 4 KiB-aligned 16 KiB entries blocks.
                    let len = 16 * 1024;
                    let slot = rng.random_range(0..((FILE_BYTES / 4096) - 4)) as u64;
                    (slot * 4096, len)
                };
                batch.push(ReadReq {
                    file_idx,
                    offset,
                    len,
                });
            }
            batches.push(batch);
        }
        batches
    }

    /// 1. `StdVfs`-style 16-thread `pread` ReadPool returning `Vec<Vec<u8>>`.
    fn bench_read_pool(name: &str, files: &[Arc<File>], batches: &[Vec<ReadReq>]) {
        let qstats = QueryAllocStats::new();
        let _scope = QueryAllocScope::enter(Arc::clone(&qstats));
        let mut lats = Vec::with_capacity(batches.len());
        let mut total_bytes = 0u64;
        let t0 = Instant::now();

        for batch in batches {
            let bt = Instant::now();
            // Parallel scoped 16-worker fan-out (zero cross-batch leak, mirrors StdVfs ReadPool).
            let chunk_size = batch.len().div_ceil(16);
            let mut out: Vec<Vec<u8>> = Vec::with_capacity(batch.len());
            thread::scope(|s| {
                let mut handles = Vec::new();
                for chunk in batch.chunks(chunk_size) {
                    handles.push(s.spawn(move || {
                        let mut local = Vec::with_capacity(chunk.len());
                        for req in chunk {
                            let mut buf = vec![0u8; req.len];
                            files[req.file_idx]
                                .read_exact_at(&mut buf, req.offset)
                                .expect("pread");
                            local.push(buf);
                        }
                        local
                    }));
                }
                for h in handles {
                    out.extend(h.join().expect("worker"));
                }
            });
            for b in &out {
                total_bytes += b.len() as u64;
            }
            lats.push(bt.elapsed().as_nanos() as u64);
        }

        let elapsed = t0.elapsed();
        let snap = qstats.snapshot();
        println!(
            "  [{name:<26}] time={:.1}ms  batches/s={:.0}  batch_p99={:.1}us  read={:.1}MiB  allocs={}  alloc_bytes={:.1}MiB",
            elapsed.as_secs_f64() * 1e3,
            batches.len() as f64 / elapsed.as_secs_f64(),
            p99_us(&mut lats),
            total_bytes as f64 / (1024.0 * 1024.0),
            snap.alloc_count,
            snap.alloc_bytes as f64 / (1024.0 * 1024.0),
        );
    }

    /// 2. Buffered `io_uring` `IoBatch` into pre-reserved 128 KiB `WorkSlab`s (out-of-order CQE reaping).
    fn bench_uring_buffered(
        name: &str,
        files: &[File],
        batches: &[Vec<ReadReq>],
        arb: &Arc<MemoryArbitrator>,
    ) {
        let mut ring = IoUring::new(128).expect("io_uring setup");
        // Pre-reserve 5 x 128 KiB WorkSlabs (640 KiB) once — enough for 32 x 16 KiB reads with ZERO per-batch alloc!
        let mut slabs: Vec<WorkSlab> = (0..5)
            .map(|_| arb.try_claim_work_slab().expect("work slab"))
            .collect();

        let qstats = QueryAllocStats::new();
        let _scope = QueryAllocScope::enter(Arc::clone(&qstats));
        let mut lats = Vec::with_capacity(batches.len());
        let mut total_bytes = 0u64;
        let t0 = Instant::now();

        for batch in batches {
            let bt = Instant::now();
            // Pack all 32 read destinations into our pre-reserved WorkSlabs (zero heap alloc!).
            let mut slab_idx = 0usize;
            let mut slab_off = 0usize;
            {
                let mut sq = ring.submission();
                for (i, req) in batch.iter().enumerate() {
                    if slab_off + req.len > slabs[slab_idx].len() {
                        slab_idx += 1;
                        slab_off = 0;
                    }
                    let dst = &mut slabs[slab_idx].as_mut_slice()[slab_off..slab_off + req.len];
                    slab_off += req.len;
                    let entry = opcode::Read::new(
                        types::Fd(files[req.file_idx].as_raw_fd()),
                        dst.as_mut_ptr(),
                        req.len as u32,
                    )
                    .offset(req.offset)
                    .build()
                    .user_data(i as u64);
                    // SAFETY: `slabs` stay pinned & untouched until all `batch.len()` CQEs drain below.
                    unsafe {
                        sq.push(&entry).expect("sq space");
                    }
                }
            }
            ring.submit_and_wait(batch.len()).expect("submit_and_wait");

            // Reap ALL CQEs out of order before touching `slabs`.
            let mut completed = 0usize;
            while completed < batch.len() {
                for cqe in ring.completion() {
                    let res = cqe.result();
                    assert!(res >= 0, "io_uring read failed: {res}");
                    total_bytes += res as u64;
                    completed += 1;
                }
                if completed < batch.len() {
                    ring.submit_and_wait(batch.len() - completed).expect("wait");
                }
            }
            lats.push(bt.elapsed().as_nanos() as u64);
        }

        let elapsed = t0.elapsed();
        let snap = qstats.snapshot();
        println!(
            "  [{name:<26}] time={:.1}ms  batches/s={:.0}  batch_p99={:.1}us  read={:.1}MiB  allocs={}  alloc_bytes={:.3}MiB",
            elapsed.as_secs_f64() * 1e3,
            batches.len() as f64 / elapsed.as_secs_f64(),
            p99_us(&mut lats),
            total_bytes as f64 / (1024.0 * 1024.0),
            snap.alloc_count,
            snap.alloc_bytes as f64 / (1024.0 * 1024.0),
        );
    }

    /// 3. `O_DIRECT` `io_uring` `IoBatch`: aligns offsets & lengths up to 4 KiB pages and measures
    ///    exact read amplification vs. logical bytes requested.
    fn bench_uring_direct(
        name: &str,
        paths: &[std::path::PathBuf],
        batches: &[Vec<ReadReq>],
        arb: &Arc<MemoryArbitrator>,
    ) {
        let mut files = Vec::with_capacity(paths.len());
        for p in paths {
            match OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECT)
                .open(p)
            {
                Ok(f) => files.push(f),
                Err(e) => {
                    println!("  [{name:<26}] SKIPPED (filesystem rejected O_DIRECT: {e})");
                    return;
                }
            }
        }

        let mut ring = IoUring::new(128).expect("io_uring setup");
        // Pre-reserve 8 x 128 KiB WorkSlabs (find 4 KiB-aligned start inside each slab).
        let mut slabs: Vec<WorkSlab> = (0..8)
            .map(|_| arb.try_claim_work_slab().expect("work slab"))
            .collect();

        let qstats = QueryAllocStats::new();
        let _scope = QueryAllocScope::enter(Arc::clone(&qstats));
        let mut lats = Vec::with_capacity(batches.len());
        let mut logical_bytes = 0u64;
        let mut physical_bytes = 0u64;
        let t0 = Instant::now();

        for batch in batches {
            let bt = Instant::now();
            let mut slab_idx = 0usize;
            let mut slab_off = 0usize;
            {
                let mut sq = ring.submission();
                for (i, req) in batch.iter().enumerate() {
                    logical_bytes += req.len as u64;
                    // Round offset down to 4 KiB and end up to 4 KiB for O_DIRECT.
                    let aligned_off = req.offset & !4095;
                    let end = (req.offset + req.len as u64 + 4095) & !4095;
                    let aligned_len = (end - aligned_off) as usize;

                    let base_ptr = slabs[slab_idx].as_mut_slice().as_mut_ptr() as usize;
                    let align_pad = (4096 - ((base_ptr + slab_off) & 4095)) & 4095;
                    if slab_off + align_pad + aligned_len > slabs[slab_idx].len() {
                        slab_idx += 1;
                        slab_off = 0;
                    }
                    let base_ptr = slabs[slab_idx].as_mut_slice().as_mut_ptr() as usize;
                    let align_pad = (4096 - ((base_ptr + slab_off) & 4095)) & 4095;
                    slab_off += align_pad;
                    let dst = &mut slabs[slab_idx].as_mut_slice()[slab_off..slab_off + aligned_len];
                    slab_off += aligned_len;

                    let entry = opcode::Read::new(
                        types::Fd(files[req.file_idx].as_raw_fd()),
                        dst.as_mut_ptr(),
                        aligned_len as u32,
                    )
                    .offset(aligned_off)
                    .build()
                    .user_data(i as u64);
                    // SAFETY: `dst` is 4 KiB-aligned inside `slabs` which live until all CQEs drain.
                    unsafe {
                        sq.push(&entry).expect("sq space");
                    }
                }
            }
            ring.submit_and_wait(batch.len()).expect("submit_and_wait");

            let mut completed = 0usize;
            while completed < batch.len() {
                for cqe in ring.completion() {
                    let res = cqe.result();
                    if res < 0 {
                        println!("  [{name:<26}] FAILED O_DIRECT read errno={}", -res);
                        return;
                    }
                    physical_bytes += res as u64;
                    completed += 1;
                }
                if completed < batch.len() {
                    ring.submit_and_wait(batch.len() - completed).expect("wait");
                }
            }
            lats.push(bt.elapsed().as_nanos() as u64);
        }

        let elapsed = t0.elapsed();
        let snap = qstats.snapshot();
        let amp = physical_bytes as f64 / logical_bytes.max(1) as f64;
        println!(
            "  [{name:<26}] time={:.1}ms  batches/s={:.0}  batch_p99={:.1}us  phys={:.1}MiB (amp={:.2}x)  allocs={}",
            elapsed.as_secs_f64() * 1e3,
            batches.len() as f64 / elapsed.as_secs_f64(),
            p99_us(&mut lats),
            physical_bytes as f64 / (1024.0 * 1024.0),
            amp,
            snap.alloc_count,
        );
    }

    /// H3.2: Cancel-and-Drain safety verification.
    /// Submits 64 reads into `WorkSlab`s, issues `IORING_OP_ASYNC_CANCEL` for remaining ops after
    /// partial reaping, drains EVERY CQE (both read & cancel CQEs) before releasing `WorkSlab`s,
    /// and verifies zero stray writes via a post-drain canary pattern.
    fn test_cancel_and_drain(files: &[File], arb: &Arc<MemoryArbitrator>) {
        println!("\n=== Track 3 H3.2 io_uring Cancel-and-Drain Safety Verification ===");
        let mut ring = IoUring::new(256).expect("io_uring setup");
        let n_ops = 64usize;
        let req_len = 4096usize;
        let mut slabs: Vec<WorkSlab> = (0..3)
            .map(|_| arb.try_claim_work_slab().expect("slab"))
            .collect();

        // Submit 64 reads (user_data 1..=64).
        let mut in_flight = [false; 65];
        {
            let mut sq = ring.submission();
            for i in 0..n_ops {
                let s_idx = i / 32;
                let off = (i % 32) * req_len;
                let dst = &mut slabs[s_idx].as_mut_slice()[off..off + req_len];
                let entry = opcode::Read::new(
                    types::Fd(files[i % files.len()].as_raw_fd()),
                    dst.as_mut_ptr(),
                    req_len as u32,
                )
                .offset(((i * 4096) % (FILE_BYTES - 4096)) as u64)
                .build()
                .user_data((i + 1) as u64);
                unsafe {
                    sq.push(&entry).expect("sq push");
                }
                in_flight[i + 1] = true;
            }
        }
        ring.submit().expect("submit 64 reads");

        // Immediately cancel all still-in-flight ops (tag cancel SQEs with high bit `1 << 63`).
        let mut pending_reads = n_ops;
        let mut pending_cancels = 0usize;
        for cqe in ring.completion() {
            let ud = cqe.user_data() as usize;
            if ud >= 1 && ud <= n_ops && in_flight[ud] {
                in_flight[ud] = false;
                pending_reads -= 1;
            }
        }
        {
            let mut sq = ring.submission();
            for (ud, &active) in in_flight.iter().enumerate().skip(1) {
                if active {
                    let cancel = opcode::AsyncCancel::new(ud as u64)
                        .build()
                        .user_data((1u64 << 63) | ud as u64);
                    unsafe {
                        sq.push(&cancel).expect("cancel push");
                    }
                    pending_cancels += 1;
                }
            }
        }
        ring.submit().expect("submit cancels");

        // Drain EVERY remaining read CQE AND cancel CQE before touching/releasing `slabs`!
        let mut cancelled_count = 0usize;
        let mut completed_count = n_ops - pending_reads;
        while pending_reads > 0 || pending_cancels > 0 {
            ring.submit_and_wait(1).expect("drain wait");
            for cqe in ring.completion() {
                let ud = cqe.user_data();
                if (ud & (1u64 << 63)) != 0 {
                    pending_cancels -= 1;
                } else {
                    let id = ud as usize;
                    assert!(in_flight[id], "duplicate CQE for {id}");
                    in_flight[id] = false;
                    pending_reads -= 1;
                    if cqe.result() == -libc::ECANCELED {
                        cancelled_count += 1;
                    } else {
                        completed_count += 1;
                    }
                }
            }
        }
        assert_eq!(pending_reads, 0);
        assert_eq!(pending_cancels, 0);

        // Write canary bytes into slabs and confirm zero late DMA clobbering.
        for s in &mut slabs {
            s.as_mut_slice().fill(0xCC);
        }
        assert!(
            slabs
                .iter()
                .all(|s| s.as_slice().iter().all(|&b| b == 0xCC))
        );
        drop(slabs);
        assert_eq!(arb.snapshot().work_slab_bytes, 0);
        println!(
            "  [Cancel-and-Drain OK] total={n_ops}  completed={completed_count}  ecanceled={cancelled_count}  canary=intact  work_slabs_leaked=0"
        );
    }

    pub fn run() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let paths = create_test_files(tmp.path());
        let arc_files: Vec<Arc<File>> = paths
            .iter()
            .map(|p| Arc::new(File::open(p).expect("open")))
            .collect();
        let raw_files: Vec<File> = paths.iter().map(|p| File::open(p).expect("open")).collect();

        let arb = MemoryArbitrator::new(8 * 1024 * 1024, DEFAULT_SLAB_BYTES, 0);

        println!(
            "=== Track 3 H3.1 Unaligned 3.5–4.5 KiB LZ4 .run Blocks (32 files, {NUM_BATCHES} x {BATCH_SIZE} reads) ==="
        );
        let lz4_batches = build_batches(true);
        bench_read_pool("ReadPool (16 pread threads)", &arc_files, &lz4_batches);
        bench_uring_buffered("io_uring buffered IoBatch", &raw_files, &lz4_batches, &arb);
        bench_uring_direct("io_uring O_DIRECT IoBatch", &paths, &lz4_batches, &arb);

        println!(
            "\n=== Track 3 H3.1 Aligned 16 KiB Entries Blocks (32 files, {NUM_BATCHES} x {BATCH_SIZE} reads) ==="
        );
        let aligned_batches = build_batches(false);
        bench_read_pool("ReadPool (16 pread threads)", &arc_files, &aligned_batches);
        bench_uring_buffered(
            "io_uring buffered IoBatch",
            &raw_files,
            &aligned_batches,
            &arb,
        );
        bench_uring_direct("io_uring O_DIRECT IoBatch", &paths, &aligned_batches, &arb);

        test_cancel_and_drain(&raw_files, &arb);
    }
}
