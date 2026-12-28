//! `SimVfs` keeps file contents in pages: no operation copies or reallocates a whole file.
//! Every append and sync is measured with a counting allocator; the bytes it allocates (or
//! grows by reallocation) stay within its own data plus a few pages. Previously one `Vec`
//! per file doubled inside appends and syncs (a 32 MiB file grew by a
//! 16 MiB reallocation, and a sync after many appends copied every unsynced byte at once into a
//! second doubling `Vec`).
//!
//! One test per binary: the allocator is global and nextest runs each test in its own process.

use std::alloc::System;
use std::sync::Arc;

use rizzdb_core::{CountingAlloc, QueryAllocScope, QueryAllocStats};
use rizzdb_log::sim::PAGE;
use rizzdb_log::{SimVfs, Vfs};

#[global_allocator]
static GLOBAL: CountingAlloc<System> = CountingAlloc::new();

/// Bytes `f` allocated or grew allocations by on the current thread.
fn allocated(stats: &QueryAllocStats, f: impl FnOnce()) -> usize {
    QueryAllocScope::flush_current();
    let before = stats.snapshot().alloc_bytes;
    f();
    QueryAllocScope::flush_current();
    let after = stats.snapshot().alloc_bytes;
    usize::try_from(after.saturating_sub(before)).expect("delta fits usize")
}

#[test]
fn appends_and_syncs_never_copy_a_whole_file() {
    let stats = QueryAllocStats::new();
    let _scope = QueryAllocScope::enter(Arc::clone(&stats));
    let vfs = SimVfs::new(7);
    // Slack per operation: the tail growing within one page, a new page, and the page list.
    let slack = 3 * PAGE;

    // A WAL segment: 8 MiB in 200-byte frames, each synced (sync per commit).
    let mut wal = vfs.create("wal-1.log").expect("create");
    let frame = vec![0xA5; 200];
    let mut worst = (0, 0);
    for _ in 0..(8 << 20) / frame.len() {
        let a = allocated(&stats, || wal.append(&frame).expect("append"));
        let s = allocated(&stats, || wal.sync_data().expect("sync"));
        worst = (worst.0.max(a), worst.1.max(s));
    }
    assert!(
        worst.0 <= frame.len() + slack,
        "append allocated {}",
        worst.0
    );
    assert!(worst.1 <= frame.len() + slack, "sync allocated {}", worst.1);

    // A checkpoint file: 32 MiB in 1 MiB blocks, then one sync.
    let mut tbl = vfs.create("1.tbl").expect("create");
    let block = vec![0x5A; 1 << 20];
    let mut worst_append = 0;
    for _ in 0..32 {
        worst_append = worst_append.max(allocated(&stats, || tbl.append(&block).expect("append")));
    }
    assert!(
        worst_append <= block.len() + slack,
        "append allocated {worst_append}"
    );
    let sync = allocated(&stats, || tbl.sync().expect("sync"));
    assert!(sync <= slack, "a sync of 32 MiB allocated {sync}");

    // Contents read back exactly, across page boundaries, and survive a crash.
    let at = (5 * PAGE - 3) as u64;
    assert_eq!(tbl.read_at(at, 10).expect("read"), vec![0x5A; 10]);
    assert_eq!(wal.read_at(8 << 20, 10).expect("read").len(), 0);
    vfs.sync_dir().expect("sync_dir");
    let crashed = vfs.crash(1);
    let f = crashed.open("1.tbl").expect("open");
    assert_eq!(f.len().expect("len"), 32 << 20);
    assert_eq!(
        vfs.durable_content("wal-1.log").expect("durable").len(),
        (8 << 20) / 200 * 200
    );
}
