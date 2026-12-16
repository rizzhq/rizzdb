use super::*;
const RES: rizzdb_core::ctx::Unmetered = rizzdb_core::ctx::Unmetered { micros: 0 };

use rizzdb_sync::sync::{AtomicU64, Ordering as AtomicOrdering};

struct CountingInner {
    data: Vec<u8>,
    bytes_read: AtomicU64,
    reads: AtomicU64,
}

#[derive(Clone)]
struct CountingReadFile(Arc<CountingInner>);

impl CountingReadFile {
    fn new(bytes: Vec<u8>) -> Self {
        Self(Arc::new(CountingInner {
            data: bytes,
            bytes_read: AtomicU64::new(0),
            reads: AtomicU64::new(0),
        }))
    }

    fn bytes_read(&self) -> u64 {
        self.0.bytes_read.load(AtomicOrdering::Relaxed)
    }

    fn reads(&self) -> u64 {
        self.0.reads.load(AtomicOrdering::Relaxed)
    }
}

impl VfsReadFile for CountingReadFile {
    fn len(&self) -> Result<u64> {
        Ok(self.0.data.len() as u64)
    }

    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let start = usize::try_from(offset)
            .unwrap_or(self.0.data.len())
            .min(self.0.data.len());
        let end = start.saturating_add(len).min(self.0.data.len());
        let slice = &self.0.data[start..end];
        self.0
            .bytes_read
            .fetch_add(slice.len() as u64, AtomicOrdering::Relaxed);
        self.0.reads.fetch_add(1, AtomicOrdering::Relaxed);
        Ok(slice.to_vec())
    }
}

#[test]
fn plurals_stem_to_their_singular_on_both_sides() {
    let stemmed = |w: &str| tokenize(w, false);
    for (plural, singular) in [
        ("Laptops", "laptop"),
        ("batteries", "battery"),
        ("boxes", "box"),
        ("switches", "switch"),
        ("classes", "class"),
        ("headphones", "headphone"),
        ("SSDs", "ssd"),
    ] {
        assert_eq!(stemmed(plural), stemmed(singular), "{plural}");
        assert_eq!(stemmed(plural), vec![singular.to_owned()], "{plural}");
    }
    // Short, numeric and `-ss` / `-us` / `-is` words stay.
    for w in ["gps", "4ks", "glass", "bus", "axis"] {
        assert_eq!(stemmed(w), vec![w.to_owned()], "{w}");
    }
    let mut idx = FtsIndex::default();
    idx.insert_doc(7, "Kinetix Apex Book", "laptops notebook");
    assert_eq!(idx.search("laptop", None, 10, &RES).unwrap().total_hits, 1);
    assert_eq!(
        idx.search("Notebooks", None, 10, &RES).unwrap().total_hits,
        1
    );
}

#[test]
fn tokenize_folds_diacritics_and_hyphen_compounds() {
    let idx_toks = tokenize("Wi-Fi 7 USB-C Příliš žluťoučký kůň", true);
    assert!(idx_toks.contains(&"wifi".to_string()));
    assert!(idx_toks.contains(&"wi".to_string()));
    assert!(idx_toks.contains(&"fi".to_string()));
    assert!(idx_toks.contains(&"7".to_string()));
    assert!(idx_toks.contains(&"usbc".to_string()));
    assert!(idx_toks.contains(&"prilis".to_string()));
    assert!(idx_toks.contains(&"zlutoucky".to_string()));
    assert!(idx_toks.contains(&"kun".to_string()));

    assert_eq!(tokenize("Wi-Fi 7", false), vec!["wifi", "7"]);
    assert_eq!(tokenize("wifi 7", false), vec!["wifi", "7"]);
}

#[test]
fn fts_matches_hyphenated_prefix_typo_and_ranks_title_first() {
    let mut idx = FtsIndex::new();
    idx.insert_doc(1, "Asus RT-BE96U Router", "Quad-band Wi-Fi 7 10GbE USB-C");
    idx.insert_doc(2, "Wi-Fi 7 Mesh Pro", "Tri-band wireless mesh system");
    idx.insert_doc(3, "Samsung Galaxy S25 Ultra", "AMOLED 120Hz 5G USB-C");
    idx.insert_doc(4, "Apple MacBook Pro 16", "M4 Max 64GB OLED laptop");

    // 1. "wifi" matches BOTH "Wi-Fi 7" docs, ranking title hit (#2) above body hit (#1).
    let r = idx.search("wifi", None, 10, &RES).unwrap();
    assert_eq!(r.total_hits, 2);
    assert_eq!(r.top_docs[0].0, 2);
    assert_eq!(r.top_docs[1].0, 1);
    assert!(!r.used_typo_fallback);

    // 2. "usbc" matches both "USB-C" docs.
    let r_usb = idx.search("usbc", None, 10, &RES).unwrap();
    assert_eq!(r_usb.total_hits, 2);
    assert!(r_usb.matched.contains(1));
    assert!(r_usb.matched.contains(3));

    // 3. Prefix matching ("sam" -> "samsung").
    let r_pre = idx.search("sam", None, 10, &RES).unwrap();
    assert_eq!(r_pre.total_hits, 1);
    assert_eq!(r_pre.top_docs[0].0, 3);

    // 4. Typo tolerance ("samsng" -> "samsung", "macbok" -> "macbook").
    let r_typo = idx.search("samsng", None, 10, &RES).unwrap();
    assert_eq!(r_typo.total_hits, 1);
    assert_eq!(r_typo.top_docs[0].0, 3);
    assert!(r_typo.used_typo_fallback);

    let r_trans = idx.search("samsugn", None, 10, &RES).unwrap();
    assert_eq!(r_trans.total_hits, 1);
    assert_eq!(r_trans.top_docs[0].0, 3);

    // 5. Filter bitmap intersection.
    let mut filter = RoaringBitmap::new();
    filter.insert(1);
    let r_filt = idx.search("wifi", Some(&filter), 10, &RES).unwrap();
    assert_eq!(r_filt.total_hits, 1);
    assert_eq!(r_filt.top_docs[0].0, 1);

    // 6. Remove doc.
    idx.remove_doc(2);
    assert_eq!(idx.doc_count(), 3);
    let r_after = idx.search("wifi", None, 10, &RES).unwrap();
    assert_eq!(r_after.total_hits, 1);
    assert_eq!(r_after.top_docs[0].0, 1);
}

#[test]
fn fts_binary_roundtrip_and_corruption_detection() {
    let mut idx = FtsIndex::new();
    idx.insert_doc(1, "Asus RT-BE96U Router", "Quad-band Wi-Fi 7 10GbE");
    idx.insert_doc(2, "NordTech Ultrabook", "OLED 64GB USB-C");
    let bytes = idx.encode_with_ts(42);
    assert_eq!(&bytes[..8], b"RZFTS\0\0\x05");
    assert_eq!(
        &bytes[bytes.len() - FOOTER_LEN + 56..bytes.len() - FOOTER_LEN + 64],
        b"RZFTS\0\0\x05"
    );
    let (ts, decoded) = FtsIndex::decode_with_ts("test.fts", &bytes).unwrap();
    assert_eq!(ts, 42);
    assert_eq!(decoded.doc_count(), 2);
    assert_eq!(
        decoded.search("wifi", None, 10, &RES).unwrap().total_hits,
        1
    );
    assert_eq!(
        decoded.search("usbc", None, 10, &RES).unwrap().total_hits,
        1
    );

    // Older v4 magic is rejected so Engine::open rebuilds the derived index cleanly.
    let mut legacy = bytes.clone();
    legacy[..8].copy_from_slice(b"RZFTS\0\0\x04");
    assert!(matches!(
        FtsIndex::decode_with_ts("test.fts", &legacy),
        Err(Error::StorageCorrupted { .. })
    ));

    // Bit-flip detection via CRC32C.
    let mut bad = bytes.clone();
    bad[16] ^= 0x01;
    assert!(matches!(
        FtsIndex::decode_with_ts("test.fts", &bad),
        Err(Error::StorageCorrupted { .. })
    ));
    // Truncation detection.
    assert!(matches!(
        FtsIndex::decode_with_ts("test.fts", &bytes[..bytes.len() - 5]),
        Err(Error::StorageCorrupted { .. })
    ));
}

#[test]
fn lazy_disk_fts_opens_without_reading_blocks_handles_high_cardinality_skus_and_delta_merges() {
    // 6,000 docs with unique SKUs -> >12,000 distinct terms (crosses both DICT_BLOCK_TERMS
    // and TYPO_SCAN_VOCAB_LIMIT).
    let mut idx = FtsIndex::new();
    for id in 1..=6_000u32 {
        let sku = format!("RZ-01-{id:06}");
        let title = if id % 10 == 0 {
            format!("{sku} NordTech OLED Ultrabook")
        } else {
            format!("{sku} Aether Studio Monitor")
        };
        idx.insert_doc(id, &title, "USB-C Wi-Fi 7 Thunderbolt");
    }
    let bytes = idx.encode_with_ts(100);
    let file_size = bytes.len() as u64;

    let counter = CountingReadFile::new(bytes);
    let reader: Box<dyn VfsReadFile> = Box::new(counter.clone());
    let (ts, mut lazy) = FtsIndex::open_reader("sku.fts", reader).unwrap();
    assert_eq!(ts, 100);
    assert_eq!(lazy.doc_count(), 6_000);
    assert!(lazy.vocab_size() >= 12_000);

    // Lazy open must read ONLY header + footer + doc_lengths + sparse index (a small fraction
    // of the total file size!).
    let open_bytes = counter.bytes_read();
    assert!(
        open_bytes < file_size / 3,
        "lazy open read too much: {open_bytes} of {file_size} bytes"
    );
    assert!(
        lazy.memory_bytes() < 64 * 1024,
        "lazy open heap too large: {} bytes",
        lazy.memory_bytes()
    );

    // Exact SKU lookup (inline singleton -> zero posting-section seek!).
    let r_sku = lazy.search("RZ-01-004242", None, 5, &RES).unwrap();
    assert_eq!(r_sku.total_hits, 1);
    assert_eq!(r_sku.top_docs[0].0, 4242);

    // Prefix + BM25 + typo fallback on >4,096-term disk dictionary.
    let r_oled = lazy.search("oled", None, 10, &RES).unwrap();
    assert_eq!(r_oled.total_hits, 600);
    let r_typo = lazy.search("ultrabok", None, 10, &RES).unwrap();
    assert_eq!(r_typo.total_hits, 600);
    assert!(r_typo.used_typo_fallback);

    // Live mutations on top of disk base: update #4242, delete #10, insert #6001.
    lazy.insert_doc(4242, "RZ-01-004242 Quantum Keyboard", "Hall-Effect QMK");
    lazy.remove_doc(10);
    lazy.insert_doc(6001, "RZ-09-006001 Quantum Mouse", "Optical 8K");

    assert_eq!(
        lazy.search("quantum", None, 10, &RES).unwrap().total_hits,
        2
    );
    assert_eq!(lazy.search("oled", None, 10, &RES).unwrap().total_hits, 599);
    assert!(
        !lazy
            .search("aether", None, 10, &RES)
            .unwrap()
            .matched
            .contains(4242)
    );

    // Stream-merge base + delta + tombstones into a fresh v3 file and reopen cleanly.
    let merged_bytes = lazy.encode_with_ts(200);
    let (ts2, reopened) = FtsIndex::decode_with_ts("merged.fts", &merged_bytes).unwrap();
    assert_eq!(ts2, 200);
    assert_eq!(reopened.doc_count(), 6_000);
    assert_eq!(
        reopened
            .search("quantum", None, 10, &RES)
            .unwrap()
            .total_hits,
        2
    );
    assert_eq!(
        reopened.search("oled", None, 10, &RES).unwrap().total_hits,
        599
    );
    assert!(
        !reopened
            .search("aether", None, 10, &RES)
            .unwrap()
            .matched
            .contains(4242)
    );
    assert_eq!(
        reopened
            .search("RZ-09-006001", None, 5, &RES)
            .unwrap()
            .total_hits,
        1
    );
}

#[test]
fn bulk_builder_produces_byte_identical_v3_and_search_results() {
    // Empty index parity.
    assert_eq!(
        FtsBulkBuilder::new().encode_with_ts(0),
        FtsIndex::new().encode_with_ts(0),
        "empty FtsBulkBuilder must match empty FtsIndex"
    );

    let mut inc = FtsIndex::new();
    let mut bulk = FtsBulkBuilder::new();
    // Mix out-of-order doc IDs, diacritics, hyphen compounds, duplicate tokens, and empty docs.
    let docs: &[(u32, &str, &str)] = &[
        (
            12,
            "Wi-Fi–Ready Monitor",
            "QD-OLED 32\" ultrawide glasses bus axis",
        ),
        (
            1,
            "RZ-01-000001 NordTech Pro Book",
            "Wi-Fi 7 USB-C Laptops OLED batteries 2.5\" SATA",
        ),
        (
            2,
            "RZ-02-000002 Aether Studio",
            "Černý řidič -- Pro-Grade headphones USB-C",
        ),
        (3, "RZ-01-000003", "NordTech Pro Pro Book switches"),
        (7, "", ""),
        (5, "NordTech USB-C", "Pro Book ultrawide"),
    ];
    let mut stream = FtsBulkBuilder::new();
    for &(id, title, body) in docs {
        inc.insert_doc(id, title, body);
        bulk.add_doc(id, title, body);
        stream.begin_doc();
        stream.add_text_field(title, true);
        stream.add_text_field(body, false);
        stream.finish_doc(id);
    }
    // Add 1,500 sequential SKUs sharing an 8-byte prefix (`sku00000...`) to exercise
    // BulkTermTable::grow(), prefix_key8 tie-breaking, and multi-block v3 streaming, plus
    // dictionary term interning via `intern_text_into` + `add_interned_terms`.
    let mut dict_cache: Vec<Option<Vec<(u32, u32)>>> = vec![None; 31];
    for i in 100u32..1_600 {
        let title = format!("SKU00000-{i:06} Brand{}", i % 17);
        let series = format!("Series-{} {} GB Wi-Fi", i % 31, (i % 4 + 1) * 16);
        inc.insert_doc(i, &title, &series);
        bulk.add_doc(i, &title, &series);
        stream.begin_doc();
        stream.add_text_field(&title, true);
        let slot = (i % 31) as usize;
        let series_prefix = format!("Series-{slot}");
        let ids = dict_cache[slot].get_or_insert_with(|| {
            let mut v = Vec::new();
            stream.intern_text_into(&series_prefix, &mut v);
            v
        });
        stream.add_interned_terms(ids, false);
        let tail = format!("{} GB Wi-Fi", (i % 4 + 1) * 16);
        stream.add_text_field(&tail, false);
        stream.finish_doc(i);
    }

    let inc_bytes = inc.encode_with_ts(42);
    let bulk_bytes = bulk.encode_with_ts(42);
    let stream_bytes = stream.encode_with_ts(42);
    assert_eq!(
        bulk_bytes, inc_bytes,
        "FtsBulkBuilder v3 bytes must be byte-for-byte identical to FtsIndex"
    );
    assert_eq!(
        stream_bytes, inc_bytes,
        "FtsBulkBuilder streaming/interning v3 bytes must be byte-for-byte identical to FtsIndex"
    );

    // Verify 2-shard and 4-shard K-way merges produce byte-for-byte identical v3 output.
    for num_shards in [2usize, 4] {
        let mut shards: Vec<FtsBulkBuilder> =
            (0..num_shards).map(|_| FtsBulkBuilder::new()).collect();
        for (idx, &(id, title, body)) in docs.iter().enumerate() {
            shards[idx % num_shards].add_doc(id, title, body);
        }
        for i in 100u32..1_600 {
            let title = format!("SKU00000-{i:06} Brand{}", i % 17);
            let series = format!("Series-{} {} GB Wi-Fi", i % 31, (i % 4 + 1) * 16);
            let bucket = ((i - 100) as usize * num_shards) / 1_500;
            shards[bucket].add_doc(i, &title, &series);
        }
        let sorted: Vec<SortedFtsShard> = shards
            .into_iter()
            .map(FtsBulkBuilder::into_sorted_shard)
            .collect();
        let mut merged_bytes = Vec::new();
        FtsBulkBuilder::write_merged_with_ts(sorted, 42, |chunk| {
            merged_bytes.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            merged_bytes, inc_bytes,
            "{num_shards}-shard merged FtsBulkBuilder must be byte-for-byte identical to FtsIndex"
        );
    }
}

#[test]
fn incremental_updates_deletes_and_reinserts_match_fresh_rebuild() {
    let mut live: std::collections::BTreeMap<u32, (String, String)> =
        std::collections::BTreeMap::new();
    let mut mem = FtsIndex::new();
    for id in 1..=200u32 {
        let title = format!("SKU-{id:04} Brand{} Laptop", id % 7);
        let body = format!("usb-c oled gen{} battery", id % 11);
        mem.insert_doc(id, &title, &body);
        live.insert(id, (title, body));
    }
    let disk_bytes = mem.encode_with_ts(10);
    let (_, mut disk) = FtsIndex::decode_with_ts("inc.fts", &disk_bytes).unwrap();
    let mut bulk_mem = {
        let mut b = FtsBulkBuilder::new();
        for (&id, (t, body)) in &live {
            b.add_doc(id, t, body);
        }
        b.into_index()
    };

    // Exercise: update existing base doc once, update same doc again in delta, delete base doc,
    // delete delta-updated doc, re-insert deleted doc with same & different terms, insert empty
    // doc, replace empty doc, and delete empty doc.
    let ops: &[(u32, Option<(&str, &str)>)] = &[
        (5, Some(("SKU-0005 Quantum Keyboard", "hall effect qmk"))),
        (5, Some(("SKU-0005 Optical Mouse", "8khz wireless"))),
        (10, None),
        (
            10,
            Some(("SKU-0010 Brand3 Laptop", "usb-c oled gen10 battery")),
        ),
        (15, Some(("SKU-0015 Temp", "ephemeral"))),
        (15, None),
        (20, Some(("", ""))),
        (20, Some(("SKU-0020 Revived", "planar magnetic"))),
        (21, Some(("", ""))),
        (21, None),
        (201, Some(("SKU-0201 Fresh Monitor", "qd-oled 240hz"))),
        (201, Some(("SKU-0201 Updated Monitor", "mini-led 144hz"))),
        (999, None), // deleting absent doc is a no-op
    ];

    for &(id, next) in ops {
        match next {
            Some((t, b)) => {
                mem.insert_doc(id, t, b);
                disk.insert_doc(id, t, b);
                bulk_mem.insert_doc(id, t, b);
                live.insert(id, (t.to_owned(), b.to_owned()));
            }
            None => {
                mem.remove_doc(id);
                disk.remove_doc(id);
                bulk_mem.remove_doc(id);
                live.remove(&id);
            }
        }
    }

    let mut expected = FtsIndex::new();
    for (&id, (t, b)) in &live {
        expected.insert_doc(id, t, b);
    }

    for (label, candidate) in [
        ("mem", &mem),
        ("disk+delta", &disk),
        ("bulk_mem", &bulk_mem),
    ] {
        assert_eq!(
            candidate.doc_count(),
            expected.doc_count(),
            "{label} doc_count"
        );
        assert_eq!(
            candidate.total_doc_len, expected.total_doc_len,
            "{label} total_doc_len"
        );
        for q in [
            "laptop",
            "quantum",
            "optical",
            "ephemeral",
            "planar",
            "mini",
            "qdoled",
            "sku0005",
            "sku0010",
            "sku0015",
            "sku0201",
            "oled",
        ] {
            let got = candidate.search(q, None, 20, &RES).unwrap();
            let exp = expected.search(q, None, 20, &RES).unwrap();
            assert_eq!(
                got.total_hits, exp.total_hits,
                "{label} total_hits for {q:?}"
            );
            assert_eq!(got.matched, exp.matched, "{label} matched for {q:?}");
            assert_eq!(got.top_docs, exp.top_docs, "{label} top_docs for {q:?}");
        }
    }

    // Streaming checkpoint merge of disk+delta must produce byte-identical v3 bytes to fresh rebuild.
    assert_eq!(disk.encode_with_ts(20), expected.encode_with_ts(20));
    assert_eq!(mem.encode_with_ts(20), expected.encode_with_ts(20));
    assert_eq!(bulk_mem.encode_with_ts(20), expected.encode_with_ts(20));

    // Deleting every doc from in-memory index must leave zero orphaned delta terms.
    for &id in live.keys() {
        mem.remove_doc(id);
    }
    assert_eq!(mem.doc_count(), 0);
    assert_eq!(mem.total_doc_len, 0);
    assert!(mem.postings.is_empty());
    assert!(mem.title_postings.is_empty());
    assert!(mem.delta_docs.is_empty());
}

#[test]
fn slow_block_max_wand_matches_brute_force_exactly_beyond_40k_docs() {
    // Seed 50,000 docs (crossing the old 40k cap) with varied lengths and place the highest-BM25
    // shortest title matches near doc_id = 49_990..49_999 so any 40k truncation would miss them.
    let mut bulk = FtsBulkBuilder::new();
    for id in 1..=50_000u32 {
        let (title, body) = if id >= 49_990 {
            ("Pro", "wireless")
        } else if id % 7 == 0 {
            (
                "NordTech Pro Studio Edition",
                "wireless gaming usb mechanical oled prograde chassis battery",
            )
        } else if id % 5 == 0 {
            (
                "Aether Wireless Gaming",
                "pro processor projector protective chassis aluminum thermal battery gen4",
            )
        } else {
            (
                "Standard Device",
                "pro wireless standard budget chassis v1 v2 v3 v4 v5 v6 v7 v8",
            )
        };
        bulk.add_doc(id, title, body);
    }
    let bytes = bulk.encode_with_ts(77);
    let (_, mut idx) = FtsIndex::decode_with_ts("wand50k.fts", &bytes).unwrap();
    // Apply a live mutation & delete to exercise block_min_dl updates + delta/tombstone merge.
    idx.insert_doc(49_995, "Pro Wireless", "");
    idx.remove_doc(49_991);

    let mut filter = RoaringBitmap::new();
    for id in (1..=50_000u32).step_by(3) {
        filter.insert(id);
    }

    let queries = [
        ("pro", None, 20),
        ("pro*", None, 20),
        ("pro", Some(&filter), 15),
        ("pro wireless", None, 20),
        ("wireless gaming", None, 15),
        ("wirel", None, 10),
        ("proje", None, 10),
        ("nordtch", None, 10),
        ("pro wireless", Some(&filter), 10),
    ];

    for (q, filt, limit) in queries {
        let got = idx.search(q, filt, limit, &RES).unwrap();
        let (top_k_hits, top_k_docs, top_k_typo) = idx.search_top_k(q, filt, limit, &RES).unwrap();
        assert_eq!(
            top_k_hits, got.total_hits,
            "search_top_k total_hits for {q:?}"
        );
        assert_eq!(top_k_docs, got.top_docs, "search_top_k top_docs for {q:?}");
        assert_eq!(
            top_k_typo, got.used_typo_fallback,
            "search_top_k typo for {q:?}"
        );

        let (resolved, _, _) = idx
            .resolve_query_tokens(q, true, &RES)
            .unwrap()
            .expect("resolved");
        let brute = wand::score_top_k_brute_force(
            &got.matched,
            &resolved,
            idx.doc_count,
            idx.total_doc_len,
            &idx.doc_lengths,
            limit,
            &RES,
        );
        assert_eq!(
            got.top_docs, brute,
            "Block-Max WAND must be bit-identical to brute-force BM25 for {q:?}"
        );
    }

    // Verify high-doc_id shortest title hits (> 49_990) actually dominate top-K for `"pro"`!
    let r_pro = idx.search("pro", None, 10, &RES).unwrap();
    assert_eq!(r_pro.total_hits, 49_999);
    assert!(
        r_pro.top_docs[0].0 >= 49_990,
        "expected shortest high-doc_id title hit at rank 0, got {:?}",
        r_pro.top_docs[0]
    );
    // Explicit `*` expands exact + prefix (`pro` + `prograde`, `processor`, `projector`, `protective`).
    let r_exact = idx.search("pro", None, 0, &RES).unwrap();
    let r_star = idx.search("pro*", None, 0, &RES).unwrap();
    assert!(r_star.total_hits >= r_exact.total_hits);
}

#[test]
fn explicit_prefix_star_vs_exact_match() {
    let mut idx = FtsIndex::new();
    idx.insert_doc(1, "MacBook Pro", "laptop");
    idx.insert_doc(2, "Protective Case", "silicone");
    idx.insert_doc(3, "4K Projector", "cinema");

    // Exact `"pro"` matches only doc 1 (no spurious prefix pollution).
    let r_exact = idx.search("pro", None, 10, &RES).unwrap();
    assert_eq!(r_exact.total_hits, 1);
    assert_eq!(r_exact.top_docs[0].0, 1);

    // Explicit `"pro*"` matches exact + prefix terms (docs 1, 2, 3), ranking exact doc 1 first.
    let r_star = idx.search("pro*", None, 10, &RES).unwrap();
    assert_eq!(r_star.total_hits, 3);
    assert_eq!(r_star.top_docs[0].0, 1);

    // Partial word `"proj"` (no exact match) still auto-expands to `"projector"`.
    let r_partial = idx.search("proj", None, 10, &RES).unwrap();
    assert_eq!(r_partial.total_hits, 1);
    assert_eq!(r_partial.top_docs[0].0, 3);
}

#[test]
fn lev1_automaton_matches_reference_distance_one_across_all_edits() {
    let query = "ultrabook";
    let auto = automaton::Lev1Automaton::new(query.as_bytes()).unwrap();
    let cases = [
        // Exact
        ("ultrabook", true),
        // Deletions (first, middle, last)
        ("ltrabook", true),
        ("ultrabok", true),
        ("ultraboo", true),
        // Insertions (first, middle, last)
        ("xultrabook", true),
        ("ultraabook", true),
        ("ultrabooks", true),
        // Substitutions (first, middle, last)
        ("oltrabook", true),
        ("ultraboxk", true),
        ("ultrabooz", true),
        // Adjacent transpositions (first, middle, last)
        ("lutrabook", true),
        ("ulrtabook", true),
        ("ultraboko", true),
        // Distance 2+ negatives
        ("ulratbook", false),
        ("ltrabok", false),
        ("oltrabok", false),
        ("ultrb", false),
        ("ultrabookxx", false),
        ("luatrbook", false),
        ("laptop", false),
        ("", false),
    ];
    for (cand, expected) in cases {
        assert_eq!(
            auto.matches(cand.as_bytes()),
            expected,
            "Lev1Automaton mismatch on {cand:?}"
        );
        assert_eq!(
            within_edit_distance_one(query, cand),
            expected,
            "within_edit_distance_one mismatch on {cand:?}"
        );
    }
}

#[test]
fn block_filter_automaton_typo_reads_minimal_disk_blocks() {
    let mut bulk = FtsBulkBuilder::new();
    for id in 1..=6_000u32 {
        let sku = format!("SKU-{id:06}");
        let title = if id % 20 == 0 {
            format!("{sku} NordTech Ultrabook")
        } else {
            format!("{sku} Brand{} Monitor", id % 50)
        };
        bulk.add_doc(id, &title, "oled chassis");
    }
    let bytes = bulk.encode_with_ts(1);
    let counter = CountingReadFile::new(bytes);
    let (_, mut lazy) = FtsIndex::open_reader("typo.fts", Box::new(counter.clone())).unwrap();
    let reads_after_open = counter.0.reads.load(AtomicOrdering::Relaxed);

    // Same-first-char typo ("ultrabok") and diff-first-char typos ("oltrabook", "ltrabook",
    // "lutrabook", "xultrabook") must all find the 300 Ultrabook docs while reading only a
    // tiny fraction of the ~94 dictionary blocks thanks to per-block Bloom pruning.
    for q in [
        "ultrabok",
        "oltrabook",
        "ltrabook",
        "lutrabook",
        "xultrabook",
    ] {
        let r = lazy.search(q, None, 10, &RES).unwrap();
        assert_eq!(r.total_hits, 300, "typo query {q:?}");
        assert!(r.used_typo_fallback, "expected typo fallback for {q:?}");
    }
    let total_typo_reads = counter.0.reads.load(AtomicOrdering::Relaxed) - reads_after_open;
    assert!(
        total_typo_reads <= 25,
        "expected Bloom+automaton pruning to avoid reading most blocks across 5 typo queries, got {total_typo_reads} reads"
    );

    // Live delta typo match on top of disk base.
    lazy.insert_doc(6_001, "Quantum Mechanical Keyboard", "qmk");
    let r_delta = lazy.search("quantm", None, 5, &RES).unwrap();
    assert_eq!(r_delta.total_hits, 1);
    assert_eq!(r_delta.top_docs[0].0, 6_001);
    assert!(r_delta.used_typo_fallback);
}

#[test]
fn lazy_disk_corruption_returns_storage_corrupted_instead_of_empty() {
    let mut idx = FtsIndex::new();
    idx.insert_doc(1, "Laptop OLED", "ultrabook wifi");
    idx.insert_doc(2, "Laptop LCD", "ultrabook ethernet");
    let mut bytes = idx.encode_with_ts(10);
    let (_, clean) = FtsIndex::decode_with_ts("corrupt.fts", &bytes).unwrap();
    let seg = clean.base.as_deref().unwrap();
    let dict_off = seg.blocks[0].block_off as usize;

    // Flip a byte inside the first dictionary block (header + footer + sparse index stay valid).
    bytes[dict_off + 2] ^= 0xff;
    let (_, broken) = FtsIndex::decode_with_ts("corrupt.fts", &bytes).unwrap();
    assert!(matches!(
        broken.search("laptop", None, 10, &RES),
        Err(Error::StorageCorrupted { .. })
    ));
    assert!(matches!(
        broken.search_top_k("laptop", None, 10, &RES),
        Err(Error::StorageCorrupted { .. })
    ));
    assert!(matches!(
        broken.search("lap*", None, 10, &RES),
        Err(Error::StorageCorrupted { .. })
    ));
    assert!(matches!(
        broken.search("laptp", None, 10, &RES),
        Err(Error::StorageCorrupted { .. })
    ));

    // Also verify CRC corruption inside posting+TF and lazy position blobs returns StorageCorrupted.
    let mut tf_idx = FtsIndex::new();
    tf_idx.insert_doc(1, "Laptop OLED OLED", "");
    tf_idx.insert_doc(2, "Laptop OLED", "");
    let raw_tf = tf_idx.encode_with_ts(11);
    let (_, clean_tf) = FtsIndex::decode_with_ts("tf_corrupt.fts", &raw_tf).unwrap();
    let seg_tf = clean_tf.base.as_deref().unwrap();
    let entry = seg_tf.lookup_entry("oled").unwrap().expect("oled entry");
    assert!(
        matches!(entry.title, Some(disk::DiskTitleRef::SameAsAll)),
        "single-column title postings must deduplicate via SameAsAll"
    );
    let disk::DiskAllRef::Range {
        offset, pos_offset, ..
    } = entry.all
    else {
        panic!("expected multi-doc Range entry for oled");
    };

    let mut bad_post = raw_tf.clone();
    bad_post[offset as usize] ^= 0xff;
    let (_, broken_post) = FtsIndex::decode_with_ts("tf_corrupt.fts", &bad_post).unwrap();
    assert!(matches!(
        broken_post.search("oled", None, 10, &RES),
        Err(Error::StorageCorrupted { .. })
    ));

    let mut bad_pos = raw_tf;
    bad_pos[pos_offset as usize] ^= 0xff;
    let (_, broken_pos) = FtsIndex::decode_with_ts("tf_corrupt.fts", &bad_pos).unwrap();
    // Non-phrase query still succeeds because position blob is lazy; phrase query detects CRC error!
    assert_eq!(
        broken_pos
            .search("oled", None, 10, &RES)
            .unwrap()
            .total_hits,
        2
    );
    assert!(matches!(
        broken_pos.search("\"laptop oled\"", None, 10, &RES),
        Err(Error::StorageCorrupted { .. })
    ));
}

#[test]
fn sparse_high_doc_ids_stay_bounded_and_roundtrip() {
    let high_id: u32 = 1_000_000_000;
    let mut idx = FtsIndex::new();
    idx.insert_doc(1, "Alpha", "laptop");
    idx.insert_doc(high_id, "Omega", "laptop oled");
    assert!(
        idx.memory_bytes() < 64 * 1024,
        "sparse doc_id allocated too much memory: {}",
        idx.memory_bytes()
    );
    let bytes = idx.encode_with_ts(7);
    let (ts, decoded) = FtsIndex::decode_with_ts("sparse.fts", &bytes).unwrap();
    assert_eq!(ts, 7);
    assert_eq!(decoded.doc_count(), 2);
    let r = decoded.search("laptop", None, 10, &RES).unwrap();
    assert_eq!(r.total_hits, 2);
    assert!(r.matched.contains(1));
    assert!(r.matched.contains(high_id));
    assert_eq!(
        decoded.search("omega", None, 10, &RES).unwrap().top_docs[0].0,
        high_id
    );
}

#[test]
fn overlay_search_matches_rebuilt_snapshot_corpus_exactly() {
    // Live index has docs 1..=5, where doc 2 was updated after snapshot, doc 5 was inserted after
    // snapshot, doc 3 was deleted in our txn, and doc 6 was inserted in our txn.
    let mut live = FtsIndex::new();
    live.insert_doc(1, "Laptop Pro", "oled");
    live.insert_doc(2, "Tablet Mini", "lcd"); // was "Laptop Air" at snapshot
    live.insert_doc(3, "Laptop Studio", "oled"); // deleted in our txn
    live.insert_doc(4, "Monitor 4K", "ips");
    live.insert_doc(5, "Laptop Ultra", "oled"); // inserted after snapshot

    let mut affected = RoaringBitmap::new();
    affected.extend([2, 3, 5, 6]);
    let mut overlay = FtsIndex::new();
    overlay.insert_doc(2, "Laptop Air", "oled");
    overlay.insert_doc(6, "Laptop Gaming", "rtx oled");

    let mut expected = FtsIndex::new();
    expected.insert_doc(1, "Laptop Pro", "oled");
    expected.insert_doc(2, "Laptop Air", "oled");
    expected.insert_doc(4, "Monitor 4K", "ips");
    expected.insert_doc(6, "Laptop Gaming", "rtx oled");

    for q in ["laptop", "oled", "tablet", "lapt*", "monitr", "gamin"] {
        let got = live
            .search_with_overlay(q, None, 2, &affected, &overlay, &RES)
            .unwrap();
        let exp = expected.search(q, None, 2, &RES).unwrap();
        assert_eq!(got.total_hits, exp.total_hits, "total_hits for {q:?}");
        assert_eq!(got.matched, exp.matched, "matched for {q:?}");
        assert_eq!(got.top_docs, exp.top_docs, "top_docs for {q:?}");
        assert_eq!(
            got.used_typo_fallback, exp.used_typo_fallback,
            "typo for {q:?}"
        );
        let (tk_hits, tk_docs, tk_typo) = live
            .search_top_k_with_overlay(q, None, 2, &affected, &overlay, &RES)
            .unwrap();
        assert_eq!(tk_hits, exp.total_hits);
        assert_eq!(tk_docs, exp.top_docs);
        assert_eq!(tk_typo, exp.used_typo_fallback);
    }
}

#[test]
fn ies_stemming_word_list_oracle_and_explicit_prefix_no_overstem() {
    // 1. `-ie` + `s` plurals agree with their singulars on both sides (and never produce `*y`).
    for (plural, singular) in [
        ("movies", "movie"),
        ("cookies", "cookie"),
        ("hoodies", "hoodie"),
        ("brownies", "brownie"),
        ("calories", "calorie"),
        ("zombies", "zombie"),
        ("smoothies", "smoothie"),
        ("selfies", "selfie"),
        ("rookies", "rookie"),
        ("beanies", "beanie"),
        ("veggies", "veggie"),
        ("neckties", "necktie"),
        ("prairies", "prairie"),
        ("ties", "tie"),
        ("pies", "pie"),
        ("lies", "lie"),
        ("dies", "die"),
    ] {
        assert_eq!(
            tokenize(plural, false),
            vec![singular.to_owned()],
            "{plural}"
        );
        assert_eq!(
            tokenize(singular, false),
            vec![singular.to_owned()],
            "{singular}"
        );
    }

    // 2. Consonant+`y` plurals continue to stem to `-y` and agree with singulars.
    for (plural, singular) in [
        ("batteries", "battery"),
        ("categories", "category"),
        ("accessories", "accessory"),
        ("stories", "story"),
        ("cities", "city"),
        ("queries", "query"),
        ("companies", "company"),
        ("deliveries", "delivery"),
        ("warranties", "warranty"),
        ("flies", "fly"),
    ] {
        assert_eq!(
            tokenize(plural, false),
            vec![singular.to_owned()],
            "{plural}"
        );
        assert_eq!(
            tokenize(singular, false),
            vec![singular.to_owned()],
            "{singular}"
        );
    }

    // 3. Invariant `-ies` nouns stay unchanged.
    for w in [
        "series",
        "species",
        "miniseries",
        "subspecies",
        "timeseries",
        "rabies",
    ] {
        assert_eq!(tokenize(w, false), vec![w.to_owned()], "{w}");
    }

    // 4. End-to-end search & explicit prefix queries (prefixes must NOT be stemmed).
    let mut idx = FtsIndex::new();
    idx.insert_doc(
        1,
        "Classic Movies & Cookies",
        "watch movie night with cookie",
    );
    idx.insert_doc(
        2,
        "TV Series Guide",
        "documentary miniseries and wildlife species",
    );
    idx.insert_doc(3, "Astronomical Telescope", "optical lens");
    idx.insert_doc(4, "Smart Television", "4k oled display");

    assert_eq!(idx.search("movie", None, 10, &RES).unwrap().total_hits, 1);
    assert_eq!(idx.search("movies", None, 10, &RES).unwrap().total_hits, 1);
    assert_eq!(idx.search("cookie", None, 10, &RES).unwrap().total_hits, 1);
    assert_eq!(idx.search("cookies", None, 10, &RES).unwrap().total_hits, 1);
    assert_eq!(idx.search("series", None, 10, &RES).unwrap().total_hits, 1);
    assert_eq!(idx.search("species", None, 10, &RES).unwrap().total_hits, 1);

    // Explicit prefix `teles*` must match ONLY `telescope` (doc 3), NOT `television` (doc 4).
    let r_teles = idx.search("teles*", None, 10, &RES).unwrap();
    assert_eq!(r_teles.total_hits, 1);
    assert_eq!(r_teles.top_docs[0].0, 3);

    // Explicit prefixes `movi*`, `movie*`, `cooki*`, `seri*`, `series*` all hit accurately.
    for (q, expected_doc) in [
        ("movi*", 1),
        ("movie*", 1),
        ("cooki*", 1),
        ("seri*", 2),
        ("series*", 2),
    ] {
        let r = idx.search(q, None, 10, &RES).unwrap();
        assert_eq!(r.total_hits, 1, "query {q:?}");
        assert_eq!(r.top_docs[0].0, expected_doc, "query {q:?}");
    }
}

#[test]
fn turkish_dotted_i_nfd_diacritics_and_non_latin_unicode_roundtrip() {
    // Turkish uppercase 'İ' (U+0130) and lowercase 'ı' (U+0131), plus NFD combining marks.
    assert_eq!(tokenize("İstanbul", false), vec!["istanbul"]);
    assert_eq!(tokenize("Işık", false), vec!["isik"]);
    assert_eq!(tokenize("Cafe\u{0301}", false), vec!["cafe"]);

    // Non-Latin scripts: Cyrillic, Greek, Arabic, whitespace-delimited CJK.
    assert_eq!(tokenize("東京 Москва", false), vec!["東京", "москва"]);
    assert_eq!(tokenize("Αθήνα القاهرة", false), vec!["αθήνα", "القاهرة"]);

    // Verify in-memory, bulk-built (TokenizeScratch), and lazy disk .fts segment all agree.
    let docs: Vec<(u32, &str, &str)> = vec![
        (1, "İstanbul Guide", "Bosphorus coffee"),
        (2, "Москва Новости", "столица"),
        (3, "東京 タワー", "日本"),
        (4, "Αθήνα Ελλάδα", "ιστορία"),
        (5, "القاهرة مصر", "النيل"),
    ];

    let mut mem = FtsIndex::new();
    let mut bulk = FtsBulkBuilder::new();
    for &(id, title, body) in &docs {
        mem.insert_doc(id, title, body);
        bulk.add_doc(id, title, body);
    }
    let encoded = bulk.encode_with_ts(9);
    assert_eq!(encoded, mem.encode_with_ts(9));
    let (_, decoded) = FtsIndex::decode_with_ts("unicode.fts", &encoded).unwrap();
    let reader: Box<dyn VfsReadFile> = Box::new(CountingReadFile::new(encoded));
    let (_, lazy) = FtsIndex::open_reader("unicode.fts", reader).unwrap();

    for (name, idx) in [("mem", &mem), ("decoded", &decoded), ("lazy", &lazy)] {
        for (query, expected_doc) in [
            ("istanbul", 1),
            ("İstanbul", 1),
            ("москва", 2),
            ("МОСКВА", 2),
            ("москв", 2), // Unicode edit-distance-1 / prefix recall
            ("東京", 3),
            ("αθήνα", 4),
            ("القاهرة", 5),
        ] {
            let r = idx.search(query, None, 10, &RES).unwrap();
            assert_eq!(r.total_hits, 1, "{name}: query {query:?}");
            assert_eq!(r.top_docs[0].0, expected_doc, "{name}: query {query:?}");
        }
    }
}

#[test]
fn true_per_doc_tf_bm25_ranks_higher_tf_above_lower_tf() {
    // Equal-length documents differing ONLY in term frequency of "oled":
    // doc 1: tf=1, doc 2: tf=2, doc 3: tf=4 (all in title, same dl=6).
    let docs: &[(u32, &str, &str)] = &[
        (1, "NordTech Laptop OLED HDR WiFi7 Black", ""),
        (2, "NordTech Laptop OLED OLED WiFi7 Black", ""),
        (3, "NordTech OLED OLED OLED OLED Black", ""),
        // Body-only high TF (tf_body=5 -> weight 5.0) beats single title hit (tf_title=1 -> weight 2.0)
        // at equal document length (dl=6).
        (4, "NordTech Laptop", "oled oled oled oled oled"),
        (5, "NordTech OLED", "alpha beta gamma delta"),
        // Filler docs so IDF is well-defined and positive.
        (6, "Aether Gaming Keyboard Mechanical RGB Silver", ""),
        (7, "Solis Compact Router Mesh WiFi7 White", ""),
        (8, "Vektor Studio Headphones ANC Bluetooth Navy", ""),
    ];

    let mut mem = FtsIndex::new();
    let mut bulk = FtsBulkBuilder::new();
    for &(id, title, body) in docs {
        mem.insert_doc(id, title, body);
        bulk.add_doc(id, title, body);
    }
    let bytes = mem.encode_with_ts(7);
    assert_eq!(bytes, bulk.encode_with_ts(7));
    let (_, disk) = FtsIndex::decode_with_ts("tf.fts", &bytes).unwrap();

    for (label, idx) in [("mem", &mem), ("disk", &disk)] {
        let res = idx.search("oled", None, 10, &RES).unwrap();
        assert_eq!(res.total_hits, 5, "{label}");
        let ids: Vec<u32> = res.top_docs.iter().map(|&(id, _)| id).collect();
        // Order by weighted TF at equal dl=6:
        // doc 3 (tf_title=4 -> w=8) > doc 4 (tf_body=5 -> w=5) > doc 2 (tf_title=2 -> w=4)
        // > doc 1 (tf_title=1 -> w=2) == doc 5 (tf_title=1, dl=6 -> w=2, tie-break id 1 < 5).
        assert_eq!(
            ids,
            vec![3, 4, 2, 1, 5],
            "{label}: top_docs={:?}",
            res.top_docs
        );
        assert!(res.top_docs[0].1 > res.top_docs[1].1, "{label}");
        assert!(res.top_docs[1].1 > res.top_docs[2].1, "{label}");
        assert!(res.top_docs[2].1 > res.top_docs[3].1, "{label}");
    }
}

#[test]
fn block_max_wand_matches_brute_force_with_varied_tf_and_phrases() {
    let mut bulk = FtsBulkBuilder::new();
    for id in 1u32..=2_500 {
        let title = match id % 25 {
            0 => "NordTech Pro Ultrabook OLED OLED OLED".to_owned(),
            1 => "Aether Pro Ultrabook OLED OLED".to_owned(),
            2 => "Solis Ultrabook Pro OLED HDR".to_owned(),
            3 => "Kinetix Pro Pro Pro Pro Laptop".to_owned(),
            4 => "Vektor Air Laptop Wi-Fi 7 OLED".to_owned(),
            _ => format!("Brand{} Compact Monitor IPS USB-C Pro #{id}", id % 11),
        };
        let body = if id % 17 == 0 {
            "oled oled pro ultrabook wireless headphones wireless headphones"
        } else if id % 7 == 0 {
            "wireless studio headphones bluetooth anc"
        } else {
            "standard catalog description item"
        };
        bulk.add_doc(id, &title, body);
    }
    let bytes = bulk.encode_with_ts(100);
    let (_, mut idx) = FtsIndex::decode_with_ts("wand_tf.fts", &bytes).unwrap();
    // Add live delta updates and deletes to verify base+delta+tombstone parity too.
    idx.remove_doc(25);
    idx.insert_doc(
        2_501,
        "Pro Ultrabook OLED OLED OLED OLED",
        "wireless headphones",
    );
    idx.insert_doc(100, "Pro Pro Ultrabook", "oled oled oled");

    let mut filt = RoaringBitmap::new();
    for id in (1u32..=2_501).step_by(3) {
        filt.insert(id);
    }

    for (q, f, limit) in [
        ("oled", None, 15),
        ("pro", None, 20),
        ("oled ultrabook", None, 15),
        ("pro wireless headphones", None, 10),
        ("\"pro ultrabook\"", None, 15),
        ("\"oled oled\"", None, 15),
        ("nordtech \"pro ultrabook\"", None, 10),
        ("\"wireless headphones\"", Some(&filt), 10),
        ("pro*", None, 15),
        ("ultrabok", None, 10),
    ] {
        let got = idx.search(q, f, limit, &RES).unwrap();
        let (tk_hits, tk_docs, tk_typo) = idx.search_top_k(q, f, limit, &RES).unwrap();
        assert_eq!(tk_hits, got.total_hits, "search_top_k hits for {q:?}");
        assert_eq!(tk_docs, got.top_docs, "search_top_k docs for {q:?}");
        assert_eq!(
            tk_typo, got.used_typo_fallback,
            "search_top_k typo for {q:?}"
        );

        let (resolved, _, _) = idx
            .resolve_query_tokens(q, true, &RES)
            .unwrap()
            .expect("resolved");
        let brute = wand::score_top_k_brute_force(
            &got.matched,
            &resolved,
            idx.doc_count,
            idx.total_doc_len,
            &idx.doc_lengths,
            limit,
            &RES,
        );
        assert_eq!(
            got.top_docs, brute,
            "Block-Max WAND must be bit-identical to brute-force Okapi BM25 for {q:?}"
        );
    }
}

#[test]
fn exact_phrase_search_positions_field_gap_compounds_lazy_io_and_overlay() {
    let docs: &[(u32, &str, &str)] = &[
        (1, "NordTech Pro Ultrabook OLED", "Fast SSD storage"),
        (2, "NordTech Ultrabook Pro OLED", "Reversed order in title"),
        (3, "NordTech Pro Gaming Ultrabook", "Non-adjacent in title"),
        // Boundary test: "pro" ends title, "ultrabook" starts body -> MUST NOT match `"pro ultrabook"`!
        (4, "NordTech Pro", "Ultrabook OLED display"),
        // Exact phrase inside body + repeated word phrase `"oled oled"`.
        (
            5,
            "Aether Laptop",
            "Featuring Pro Ultrabook OLED OLED panel",
        ),
        // Hyphenated compound phrase: `"wi-fi 7"` and `"wifi 7"` both match `"Wi-Fi 7"`.
        (6, "Stratos Mesh Router Wi-Fi 7", "Tri-band 10GbE"),
        // Single-token exact quote `"pro"` must not expand to `"projector"`.
        (7, "PrismLab Projector 4K", "Cinema screen"),
    ];

    let mut mem = FtsIndex::new();
    let mut bulk = FtsBulkBuilder::new();
    for &(id, title, body) in docs {
        mem.insert_doc(id, title, body);
        bulk.add_doc(id, title, body);
    }
    let bytes = mem.encode_with_ts(55);
    assert_eq!(bytes, bulk.encode_with_ts(55));
    let counter = CountingReadFile::new(bytes.clone());
    let (_, disk) = FtsIndex::open_reader("phrase.fts", Box::new(counter.clone())).unwrap();

    for (label, idx) in [("mem", &mem), ("disk", &disk)] {
        // 1. `"pro ultrabook"` matches ONLY docs 1 (title) and 5 (body); rejects reversed (2),
        //    non-adjacent (3), and cross-field title->body boundary (4).
        let r_phrase = idx.search("\"pro ultrabook\"", None, 10, &RES).unwrap();
        let mut got_ids: Vec<u32> = r_phrase.matched.iter().collect();
        got_ids.sort_unstable();
        assert_eq!(got_ids, vec![1, 5], "{label}: phrase \"pro ultrabook\"");
        // Doc 1 has title boost (2x) + shorter dl -> ranks above doc 5 (body).
        assert_eq!(r_phrase.top_docs[0].0, 1, "{label}");

        // 2. Repeated-word contiguous phrase `"oled oled"` matches ONLY doc 5.
        let r_dup = idx.search("\"oled oled\"", None, 10, &RES).unwrap();
        assert_eq!(r_dup.matched.iter().collect::<Vec<_>>(), vec![5], "{label}");

        // 3. Mixed free term + phrase: `nordtech "pro ultrabook"` matches ONLY doc 1.
        let r_mix = idx
            .search("nordtech \"pro ultrabook\"", None, 10, &RES)
            .unwrap();
        assert_eq!(r_mix.matched.iter().collect::<Vec<_>>(), vec![1], "{label}");

        // 4. Hyphenated compound phrase: both `"wi-fi 7"` and `"wifi 7"` match doc 6.
        let r_wifi1 = idx.search("\"wi-fi 7\"", None, 10, &RES).unwrap();
        let r_wifi2 = idx.search("\"wifi 7\"", None, 10, &RES).unwrap();
        assert_eq!(
            r_wifi1.matched.iter().collect::<Vec<_>>(),
            vec![6],
            "{label}"
        );
        assert_eq!(
            r_wifi2.matched.iter().collect::<Vec<_>>(),
            vec![6],
            "{label}"
        );

        // 5. Single-token quoted exact-only `"proj"` does NOT prefix-expand to `"projector"`.
        let r_exact_only = idx.search("\"proj\"", None, 10, &RES).unwrap();
        assert_eq!(r_exact_only.total_hits, 0, "{label}");
        let r_unquoted = idx.search("proj", None, 10, &RES).unwrap();
        assert_eq!(r_unquoted.total_hits, 1, "{label}");
    }

    // 6. Verify non-phrase query never reads position blobs from disk.
    let c2 = CountingReadFile::new(bytes);
    let (_, fresh_disk) = FtsIndex::open_reader("lazy_pos.fts", Box::new(c2.clone())).unwrap();
    let reads_before = c2.reads();
    let _ = fresh_disk.search("pro", None, 10, &RES).unwrap();
    let reads_after_non_phrase = c2.reads();
    // Position cache must still be empty after a non-phrase query!
    let seg = fresh_disk.base.as_ref().expect("disk segment");
    assert_eq!(
        rizzdb_sync::sync::lock(&seg.position_cache).total_bytes(),
        0,
        "non-phrase query must not populate position_cache"
    );
    let _ = fresh_disk
        .search("\"pro ultrabook\"", None, 10, &RES)
        .unwrap();
    assert!(
        c2.reads() > reads_after_non_phrase && reads_after_non_phrase > reads_before,
        "phrase query loads positions lazily on demand"
    );

    // 7. MVCC overlay parity for phrases and TF updates.
    let mut affected = RoaringBitmap::new();
    affected.insert(1); // Remove doc 1's phrase match
    affected.insert(2); // Replace doc 2 to now match `"pro ultrabook"` with high TF
    let mut overlay = FtsIndex::new();
    overlay.insert_doc(2, "Pro Ultrabook Pro Ultrabook", "");
    overlay.insert_doc(99, "BrandNew Pro Ultrabook", "");

    let ov_res = disk
        .search_with_overlay("\"pro ultrabook\"", None, 10, &affected, &overlay, &RES)
        .unwrap();
    let mut ov_ids: Vec<u32> = ov_res.matched.iter().collect();
    ov_ids.sort_unstable();
    assert_eq!(ov_ids, vec![2, 5, 99]);
    // Doc 2 repeats both terms in title -> must rank #1!
    assert_eq!(ov_res.top_docs[0].0, 2);
}

#[test]
fn high_tf_bm25_is_ieee754_monotonic_and_field_transitions_preserve_gap() {
    // Verify IEEE-754 monotonicity across high TF values (including the 1871 vs 1872 case).
    let idf = ((1000.0_f32 - 10.0 + 0.5) / (10.0 + 0.5) + 1.0).ln();
    for (dl, avgdl) in [
        (1u16, 100.0_f32),
        (1872u16, 20_000.0_f32),
        (50u16, 50.0_f32),
    ] {
        let mut prev = 0.0_f32;
        for tf in 1u32..=2_500 {
            let cur = wand::bm25_term(idf, tf as f32, dl, avgdl);
            assert!(
                cur >= prev,
                "BM25 must be non-decreasing in tf (dl={dl}, avgdl={avgdl}, tf={tf}: {cur} < {prev})"
            );
            prev = cur;
        }
    }

    // Body fed before title in FtsBulkBuilder must still insert FIELD_POS_GAP.
    let mut builder = FtsBulkBuilder::new();
    builder.begin_doc();
    builder.add_text_field("alpha pro", false);
    builder.add_text_field("ultrabook omega", true);
    builder.finish_doc(1);
    let bytes = builder.encode_with_ts(1);
    let (_, idx) = FtsIndex::decode_with_ts("gap.fts", &bytes).unwrap();
    assert_eq!(
        idx.search("\"pro ultrabook\"", None, 10, &RES)
            .unwrap()
            .total_hits,
        0
    );
    assert_eq!(
        idx.search("\"alpha pro\"", None, 10, &RES)
            .unwrap()
            .total_hits,
        1
    );
    assert_eq!(
        idx.search("\"ultrabook omega\"", None, 10, &RES)
            .unwrap()
            .total_hits,
        1
    );

    // PostingList::merge_disjoint must drop stale extra_tf when right-hand replaces with tf == 1.
    let mut bm_a = RoaringBitmap::new();
    bm_a.insert(1);
    bm_a.insert(2);
    let a = disk::PostingList::from_parts(bm_a, vec![(1, 5), (2, 3)]);
    let mut bm_b = RoaringBitmap::new();
    bm_b.insert(1);
    let b = disk::PostingList::from_parts(bm_b, Vec::new());
    let merged = a.merge_disjoint(&b);
    assert_eq!(merged.tf_of(1), 1);
    assert_eq!(merged.tf_of(2), 3);
}

#[test]
fn wand_top_k_with_ties_matches_brute_force_cutoff() {
    let mut idx = FtsIndex::new();
    // Create 1,200 docs across 10 WAND blocks with deliberate massive tie groups + rare high-TF
    // winners so both strict-above and boundary-tie collection are heavily exercised.
    for d in 1u32..=1_200 {
        let (title, body) = match d % 40 {
            0 => ("pro pro laptop", "pro oled laptop"),
            1 => ("pro laptop", "oled display"),
            2..=19 => ("pro ultrabook", "fast sleek aluminum"),
            20..=29 => ("ultrabook", "pro oled portable device"),
            _ => ("pro gadget", "wireless mouse keyboard"),
        };
        idx.insert_doc(d, title, body);
    }

    let bytes = idx.encode_with_ts(1);
    let (_, disk_idx) = FtsIndex::decode_with_ts("ties.fts", &bytes).unwrap();

    for (label, index) in [("mem", &idx), ("disk", &disk_idx)] {
        for q in [
            "pro",
            "pro oled",
            "ultrabook*",
            "ultrabok",
            "\"pro ultrabook\"",
        ] {
            let full = index.search(q, None, usize::MAX, &RES).unwrap().top_docs;
            for k in [1usize, 5, 20, 50, 200, 1_500] {
                let (_, got, _) = index.search_top_k_with_ties(q, None, k, &RES).unwrap();
                let expected: Vec<(u32, f32)> = if full.len() <= k {
                    full.clone()
                } else {
                    let cutoff_bits = full[k - 1].1.to_bits();
                    let cutoff = full[k - 1].1;
                    full.iter()
                        .copied()
                        .filter(|&(_, s)| s > cutoff || s.to_bits() == cutoff_bits)
                        .collect()
                };
                assert_eq!(
                    got.len(),
                    expected.len(),
                    "{label} q={q:?} k={k}: len mismatch"
                );
                for (a, b) in got.iter().zip(expected.iter()) {
                    assert_eq!(a.0, b.0, "{label} q={q:?} k={k}: doc_id mismatch");
                    assert_eq!(
                        a.1.to_bits(),
                        b.1.to_bits(),
                        "{label} q={q:?} k={k}: score bits mismatch"
                    );
                }
            }
        }
    }

    // Also verify MVCC overlay tie-inclusive search.
    let mut affected = RoaringBitmap::new();
    let mut overlay = FtsIndex::new();
    for d in [1u32, 40, 80, 120] {
        affected.insert(d);
    }
    overlay.insert_doc(40, "pro ultrabook", "fast sleek aluminum");
    overlay.insert_doc(9_999, "pro pro pro", "pro");
    let full_ov = disk_idx
        .search_with_overlay("pro", None, usize::MAX, &affected, &overlay, &RES)
        .unwrap()
        .top_docs;
    for k in [1usize, 5, 35, 100] {
        let (_, got, _) = disk_idx
            .search_top_k_with_ties_overlay("pro", None, k, &affected, &overlay, &RES)
            .unwrap();
        let expected: Vec<(u32, f32)> = if full_ov.len() <= k {
            full_ov.clone()
        } else {
            let cutoff = full_ov[k - 1].1;
            let cutoff_bits = cutoff.to_bits();
            full_ov
                .iter()
                .copied()
                .filter(|&(_, s)| s > cutoff || s.to_bits() == cutoff_bits)
                .collect()
        };
        assert_eq!(got.len(), expected.len(), "overlay k={k}: len mismatch");
        for (a, b) in got.iter().zip(expected.iter()) {
            assert_eq!(a.0, b.0);
            assert_eq!(a.1.to_bits(), b.1.to_bits());
        }
    }
}

#[test]
fn fts_open_reader_enforces_section_caps_and_bounded_cache_bounds() {
    use rizzdb_log::VfsReadFile;

    struct SyntheticFtsReader {
        virtual_len: u64,
        header: [u8; HEADER_LEN],
        footer: [u8; FOOTER_LEN],
        dl_offset: u64,
        dl_raw: Vec<u8>,
    }

    impl VfsReadFile for SyntheticFtsReader {
        fn len(&self) -> rizzdb_core::Result<u64> {
            Ok(self.virtual_len)
        }
        fn read_at(&self, offset: u64, len: usize) -> rizzdb_core::Result<Vec<u8>> {
            if offset == 0 && len == HEADER_LEN {
                return Ok(self.header.to_vec());
            }
            if offset == self.virtual_len - FOOTER_LEN as u64 && len == FOOTER_LEN {
                return Ok(self.footer.to_vec());
            }
            if offset == self.dl_offset && len == self.dl_raw.len() {
                return Ok(self.dl_raw.clone());
            }
            panic!("unexpected read_at(offset={offset}, len={len}) bypassed section cap!");
        }
    }

    let make_footer = |dl_offset: u64,
                       dict_index_offset: u64,
                       dict_index_len: u32,
                       sparse_dl_count: u32|
     -> [u8; FOOTER_LEN] {
        let mut f = [0u8; FOOTER_LEN];
        f[0..8].copy_from_slice(&1u64.to_le_bytes()); // persisted_ts
        f[24..28].copy_from_slice(&0u32.to_le_bytes()); // dl_len = 0
        f[28..36].copy_from_slice(&dl_offset.to_le_bytes());
        f[44..52].copy_from_slice(&dict_index_offset.to_le_bytes());
        f[52..56].copy_from_slice(&dict_index_len.to_le_bytes());
        f[56..64].copy_from_slice(MAGIC_V5);
        f[64..68].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        f[68..72].copy_from_slice(&sparse_dl_count.to_le_bytes());
        let crc = rizzdb_log::crc32c(&f[..72]);
        f[72..76].copy_from_slice(&crc.to_le_bytes());
        f
    };

    let mut hdr = [0u8; HEADER_LEN];
    hdr[0..8].copy_from_slice(MAGIC_V5);
    hdr[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    let empty_dl_crc = rizzdb_log::crc32c(&[]).to_le_bytes().to_vec();

    // 1. Oversized file (> MAX_FTS_FILE_LEN) rejected before any read_at.
    let err = FtsIndex::open_reader(
        "huge.fts",
        Box::new(SyntheticFtsReader {
            virtual_len: MAX_FTS_FILE_LEN + 1,
            header: hdr,
            footer: make_footer(12, 16, 4, 0),
            dl_offset: 12,
            dl_raw: empty_dl_crc.clone(),
        }),
    )
    .unwrap_err();
    assert!(matches!(err, rizzdb_core::Error::StorageCorrupted { .. }));

    // 2. Oversized sparse_dl_count (> MAX_SPARSE_DOC_LENGTHS) rejected before read_at.
    let bad_sparse = (MAX_SPARSE_DOC_LENGTHS as u32) + 1;
    let virtual_len = 512 * 1024 * 1024u64;
    let footer_off = virtual_len - FOOTER_LEN as u64;
    let err = FtsIndex::open_reader(
        "sparse.fts",
        Box::new(SyntheticFtsReader {
            virtual_len,
            header: hdr,
            footer: make_footer(12, footer_off - 4, 4, bad_sparse),
            dl_offset: 12,
            dl_raw: empty_dl_crc.clone(),
        }),
    )
    .unwrap_err();
    assert!(matches!(err, rizzdb_core::Error::StorageCorrupted { .. }));

    // 3. Oversized dict_index_len (> MAX_DICT_INDEX_LEN) rejected before read_at.
    let bad_dict_len = (MAX_DICT_INDEX_LEN as u32) + 4;
    let err = FtsIndex::open_reader(
        "dict.fts",
        Box::new(SyntheticFtsReader {
            virtual_len,
            header: hdr,
            footer: make_footer(12, footer_off - u64::from(bad_dict_len), bad_dict_len, 0),
            dl_offset: 12,
            dl_raw: empty_dl_crc,
        }),
    )
    .unwrap_err();
    assert!(matches!(err, rizzdb_core::Error::StorageCorrupted { .. }));

    // 4. BoundedCache::insert skips entries exceeding max_bytes without evicting valid entries.
    let mut cache: BoundedCache<u32, u32> = BoundedCache::new(8, 100);
    cache.insert(1, 10, 40);
    cache.insert(2, 20, 40);
    cache.insert(3, 30, 101); // oversized -> must be ignored, keeping 1 and 2 intact!
    assert_eq!(cache.get(&1), Some(10));
    assert_eq!(cache.get(&2), Some(20));
    assert_eq!(cache.get(&3), None);
    assert_eq!(cache.total_bytes(), 80);
}

#[test]
fn prefix_expansion_merges_base_and_delta_in_sorted_order_before_cap() {
    // Populate a lazy disk-backed base with 70 terms (`pref010`..`pref079`, exceeding the
    // 64-term prefix expansion cap), then insert a lexicographically earlier term `pref001` into
    // the in-memory delta. Prefix expansion must merge base and delta in sorted term order before
    // truncating so `pref001` is never hidden behind the full base cap.
    let mut builder = FtsIndex::new();
    for i in 10u32..80 {
        let term = format!("pref{i:03}");
        builder.insert_doc(i, &term, &term);
    }
    let encoded = builder.encode_with_ts(1);
    let reader: Box<dyn VfsReadFile> = Box::new(CountingReadFile::new(encoded));
    let (_, mut idx) = FtsIndex::open_reader("prefix_cap.fts", reader).unwrap();

    idx.insert_doc(1, "pref001", "pref001");

    let res = idx.search("pref*", None, 100, &RES).unwrap();
    assert!(
        res.matched.contains(1),
        "lexicographically earlier delta term pref001 must not be dropped when base fills cap"
    );
    assert_eq!(
        res.total_hits, 64,
        "merged prefix expansion must still respect the 64-term cap"
    );
}

#[test]
fn query_filtered_bounded_insert_matches_full_index_bm25_and_caps_memory() {
    let docs: Vec<(u32, String, String)> = vec![
        (
            1,
            "Quantum Laptop Pro".into(),
            "fast quantum processor".into(),
        ),
        (2, "Budget Notebook".into(), "everyday office tasks".into()),
        (
            3,
            "Quantum Physics Guide".into(),
            "entanglement and quantum mechanics".into(),
        ),
        (
            4,
            "Photographic Telescope".into(),
            "deep space optics lens".into(),
        ),
        (
            5,
            "Noise Document".into(),
            "alpha beta gamma delta epsilon zeta eta theta".into(),
        ),
    ];

    let mut full = FtsIndex::new();
    for (id, t, b) in &docs {
        full.insert_doc(*id, t, b);
    }

    for q in [
        "quantum",
        "\"quantum mechanics\"",
        "teles*",
        "quamtum", // 1-edit typo fallback
    ] {
        let filter = FtsQueryFilter::from_query(q);
        let mut filtered = FtsIndex::new();
        let mut scratch = FtsInsertScratch::default();
        let mut approx = 0usize;
        for (id, t, b) in &docs {
            filtered
                .insert_doc_for_query_bounded(
                    *id,
                    t,
                    b,
                    &filter,
                    &mut scratch,
                    &mut approx,
                    1024 * 1024,
                )
                .unwrap();
        }
        assert!(
            filtered.vocab_size() < full.vocab_size(),
            "query {q:?} must prune unrelated terms"
        );
        let r_full = full.search(q, None, 10, &RES).unwrap();
        let r_filt = filtered.search(q, None, 10, &RES).unwrap();
        assert_eq!(r_filt.total_hits, r_full.total_hits, "query {q:?}");
        assert_eq!(r_filt.matched, r_full.matched, "query {q:?}");
        assert_eq!(
            r_filt.used_typo_fallback, r_full.used_typo_fallback,
            "query {q:?}"
        );
        assert_eq!(r_filt.top_docs.len(), r_full.top_docs.len(), "query {q:?}");
        for ((d1, s1), (d2, s2)) in r_filt.top_docs.iter().zip(r_full.top_docs.iter()) {
            assert_eq!(d1, d2, "query {q:?}");
            assert!(
                (s1 - s2).abs() < 1e-6,
                "BM25 mismatch for {q:?} doc {d1}: {s1} vs {s2}"
            );
        }
    }

    // Tight budget must reject high-frequency matching queries cleanly instead of OOMing.
    let filter = FtsQueryFilter::from_query("common");
    let mut bounded = FtsIndex::new();
    let mut scratch = FtsInsertScratch::default();
    let mut approx = 0usize;
    let mut hit_cap = false;
    for id in 0..500u32 {
        match bounded.insert_doc_for_query_bounded(
            id,
            "common common",
            "common common common",
            &filter,
            &mut scratch,
            &mut approx,
            1024,
        ) {
            Ok(_) => {}
            Err(Error::MemoryBudgetExceeded { .. }) => {
                hit_cap = true;
                break;
            }
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }
    assert!(
        hit_cap,
        "tight fallback budget must return MemoryBudgetExceeded"
    );
}
