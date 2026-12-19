//! Fast-tier (`[profile.ci]`) smoke tests for `rizzdb-bench`: a 1-seed multi-writer crash cycle
//! (`multi_writer_crash_smoke`) and a small-scale larger-than-memory oracle smoke
//! (`ltm_oracle_smoke`) exercising row/column LSM, out-of-row blobs, all five secondary index
//! families, OLTP, search, all four spilling analytical operators, and reopen.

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

#[test]
fn ltm_oracle_smoke() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let opts = rizzdb_bench::ltm_oracle::LtmOracleOptions {
        dir: tmp.path().to_path_buf(),
        budget_bytes: 2_560 << 10,
        data_bytes: 4 << 20,
        oltp_ops: 24,
        // Debug test binary includes nextest/test harness overhead; the >= 10x data ratio and
        // tight RSS multiple bound are enforced on the dedicated 64 MiB / 2 GiB release nightly run.
        max_rss_multiple: 64.0,
        require_min_ratio: 1.0,
        require_spills: true,
        seed: 1,
    };
    let report = rizzdb_bench::ltm_oracle::run_ltm_oracle(&opts, &|| 0);
    assert!(
        report.passed,
        "ltm_oracle_smoke failed: {:?}\n{report:#?}",
        report.failures
    );
}

#[test]
fn whole_engine_sim_smoke() {
    seed::for_each_seed(2, |s| {
        let stats =
            rizzdb_bench::sim::run_seed(s, 600).unwrap_or_else(|f| panic!("{}", f.render()));
        assert_eq!(stats.ops, 600, "seed {s}: {stats:?}");
        assert!(stats.commits > 0, "seed {s}: {stats:?}");
        assert!(stats.liveness_ok, "seed {s}: {stats:?}");
    });
}
