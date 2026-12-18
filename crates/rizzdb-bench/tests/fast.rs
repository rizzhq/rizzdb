//! Fast-tier (`[profile.ci]`) crash smoke for `rizzdb-bench`: runs a 1-seed multi-writer crash
//! cycle on every push so `SimHaltClock`, concurrent group commit, and post-crash index recovery
//! across all four index families are exercised before `nightly.yml`.

use rizzdb_seed as seed;

#[test]
fn multi_writer_crash_smoke() {
    seed::for_each_seed(1, |s| {
        let stats =
            rizzdb_bench::crash::multi_writer_crash_loop(48, 2, 2, s, rizzdb_txn::RowStorage::Lsm);
        assert_eq!(stats.iterations, 2, "seed {s}: {stats:?}");
        assert!(stats.sync_commits > 0, "seed {s}: {stats:?}");
        assert_eq!(stats.clean_row_checks, 2, "seed {s}: {stats:?}");
        assert!(stats.ordered_checked >= 2, "seed {s}: {stats:?}");
        assert_eq!(stats.fts_checked, 2, "seed {s}: {stats:?}");
        assert_eq!(stats.json_bitmap_checked, 2, "seed {s}: {stats:?}");
        assert!(
            stats.index_oracle.bitmap_checked >= 2
                && stats.index_oracle.ordered_checked >= 2
                && stats.index_oracle.json_bitmap_checked >= 2
                && stats.index_oracle.fulltext_checked >= 2
                && stats.index_oracle.queries_checked > 0,
            "seed {s}: index oracle coverage: {stats:?}"
        );
    });
}
