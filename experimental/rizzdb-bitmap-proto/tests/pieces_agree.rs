//! Any number of pieces, in memory or in files, answers as the table does.

use rizzdb_bitmap_proto::{
    FacetQuery, FileStore, MemStore, Signed, build_pieces, candidates, facets, merge,
};

/// 2,000 rows with three positions of 5, 7 and 2 values.
fn table() -> Vec<(u64, Vec<i64>)> {
    (0..2_000u64)
        .map(|id| {
            (
                id * 3,
                vec![(id % 5) as i64, (id / 3 % 7) as i64, (id % 11 % 2) as i64],
            )
        })
        .collect()
}

fn queries() -> Vec<FacetQuery> {
    vec![
        FacetQuery {
            filters: vec![(0, 2)],
            selections: vec![(1, vec![1, 4]), (2, vec![1])],
            counts: vec![0, 1, 2],
        },
        FacetQuery {
            filters: Vec::new(),
            selections: vec![(0, vec![0, 3])],
            counts: vec![0, 1],
        },
        FacetQuery {
            filters: Vec::new(),
            selections: Vec::new(),
            counts: vec![2],
        },
        FacetQuery {
            filters: vec![(0, 1), (2, 0)],
            selections: Vec::new(),
            counts: vec![1],
        },
    ]
}

#[test]
fn every_piece_count_answers_as_one_piece() {
    let rows = table();
    let mutable = [(1, 7), (2, 2)];
    let one = MemStore::new(build_pieces(&rows, 3, 1, 0.0, &mutable));
    // The single piece is the table itself: check one count by hand.
    let all = facets(&one, &queries()[2]);
    assert_eq!(all.matched, 2_000);
    let ones = rows.iter().filter(|(_, c)| c[2] == 1).count() as u64;
    assert_eq!(all.counts[0], vec![(0, 2_000 - ones), (1, ones)]);

    let dir = tempfile::tempdir().expect("a directory");
    for n in [2, 5, 9] {
        let pieces = build_pieces(&rows, 3, n, 0.3 / (n - 1) as f64, &mutable);
        assert!(
            pieces[1..].iter().all(|p| !p.touched.is_empty()),
            "every piece rewrites rows"
        );
        assert_eq!(merge(&pieces), build_pieces(&rows, 3, 1, 0.0, &mutable)[0]);
        let files = FileStore::create(&dir.path().join(n.to_string()), &pieces).expect("files");
        let signed = Signed::new(&pieces);
        assert!(signed.delta_rows() > 0, "deltas hold changes");
        let mem = MemStore::new(pieces);
        for q in queries() {
            let want = facets(&one, &q);
            assert_eq!(facets(&mem, &q), want, "{n} pieces in memory: {q:?}");
            assert_eq!(facets(&files, &q), want, "{n} piece files: {q:?}");
            assert_eq!(facets(&signed, &q), want, "{n} signed pieces: {q:?}");
            assert_eq!(
                candidates(&signed, &q.filters, &q.selections),
                candidates(&one, &q.filters, &q.selections)
            );
            files.clear_cache();
            assert_eq!(facets(&files, &q), want, "{n} piece files, cold: {q:?}");
            assert_eq!(
                candidates(&mem, &q.filters, &q.selections),
                candidates(&one, &q.filters, &q.selections)
            );
        }
    }
}
