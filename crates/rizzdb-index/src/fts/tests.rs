use super::*;
use rizzdb_base::sync::{AtomicU64, Ordering as AtomicOrdering};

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
    assert_eq!(idx.search("laptop", None, 10).unwrap().total_hits, 1);
    assert_eq!(idx.search("Notebooks", None, 10).unwrap().total_hits, 1);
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
    let r = idx.search("wifi", None, 10).unwrap();
    assert_eq!(r.total_hits, 2);
    assert_eq!(r.top_docs[0].0, 2);
    assert_eq!(r.top_docs[1].0, 1);
    assert!(!r.used_typo_fallback);

    // 2. "usbc" matches both "USB-C" docs.
    let r_usb = idx.search("usbc", None, 10).unwrap();
    assert_eq!(r_usb.total_hits, 2);
    assert!(r_usb.matched.contains(1));
    assert!(r_usb.matched.contains(3));

    // 3. Prefix matching ("sam" -> "samsung").
    let r_pre = idx.search("sam", None, 10).unwrap();
    assert_eq!(r_pre.total_hits, 1);
    assert_eq!(r_pre.top_docs[0].0, 3);

    // 4. Typo tolerance ("samsng" -> "samsung", "macbok" -> "macbook").
    let r_typo = idx.search("samsng", None, 10).unwrap();
    assert_eq!(r_typo.total_hits, 1);
    assert_eq!(r_typo.top_docs[0].0, 3);
    assert!(r_typo.used_typo_fallback);

    let r_trans = idx.search("samsugn", None, 10).unwrap();
    assert_eq!(r_trans.total_hits, 1);
    assert_eq!(r_trans.top_docs[0].0, 3);

    // 5. Filter bitmap intersection.
    let mut filter = RoaringBitmap::new();
    filter.insert(1);
    let r_filt = idx.search("wifi", Some(&filter), 10).unwrap();
    assert_eq!(r_filt.total_hits, 1);
    assert_eq!(r_filt.top_docs[0].0, 1);

    // 6. Remove doc.
    idx.remove_doc(2);
    assert_eq!(idx.doc_count(), 3);
    let r_after = idx.search("wifi", None, 10).unwrap();
    assert_eq!(r_after.total_hits, 1);
    assert_eq!(r_after.top_docs[0].0, 1);
}

#[test]
fn fts_binary_roundtrip_and_corruption_detection() {
    let mut idx = FtsIndex::new();
    idx.insert_doc(1, "Asus RT-BE96U Router", "Quad-band Wi-Fi 7 10GbE");
    idx.insert_doc(2, "NordTech Ultrabook", "OLED 64GB USB-C");
    let bytes = idx.encode_with_ts(42);
    assert_eq!(&bytes[..8], b"RZFTS\0\0\x04");
    assert_eq!(
        &bytes[bytes.len() - FOOTER_LEN + 56..bytes.len() - FOOTER_LEN + 64],
        b"RZFTS\0\0\x04"
    );
    let (ts, decoded) = FtsIndex::decode_with_ts("test.fts", &bytes).unwrap();
    assert_eq!(ts, 42);
    assert_eq!(decoded.doc_count(), 2);
    assert_eq!(decoded.search("wifi", None, 10).unwrap().total_hits, 1);
    assert_eq!(decoded.search("usbc", None, 10).unwrap().total_hits, 1);

    // Pre-unification magic (`RZFTS004`) is rejected so open rebuilds the derived index.
    let mut legacy = bytes.clone();
    legacy[..8].copy_from_slice(b"RZFTS004");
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
    let r_sku = lazy.search("RZ-01-004242", None, 5).unwrap();
    assert_eq!(r_sku.total_hits, 1);
    assert_eq!(r_sku.top_docs[0].0, 4242);

    // Prefix + BM25 + typo fallback on >4,096-term disk dictionary.
    let r_oled = lazy.search("oled", None, 10).unwrap();
    assert_eq!(r_oled.total_hits, 600);
    let r_typo = lazy.search("ultrabok", None, 10).unwrap();
    assert_eq!(r_typo.total_hits, 600);
    assert!(r_typo.used_typo_fallback);

    // Live mutations on top of disk base: update #4242, delete #10, insert #6001.
    lazy.insert_doc(4242, "RZ-01-004242 Quantum Keyboard", "Hall-Effect QMK");
    lazy.remove_doc(10);
    lazy.insert_doc(6001, "RZ-09-006001 Quantum Mouse", "Optical 8K");

    assert_eq!(lazy.search("quantum", None, 10).unwrap().total_hits, 2);
    assert_eq!(lazy.search("oled", None, 10).unwrap().total_hits, 599);
    assert!(
        !lazy
            .search("aether", None, 10)
            .unwrap()
            .matched
            .contains(4242)
    );

    // Stream-merge base + delta + tombstones into a fresh v3 file and reopen cleanly.
    let merged_bytes = lazy.encode_with_ts(200);
    let (ts2, reopened) = FtsIndex::decode_with_ts("merged.fts", &merged_bytes).unwrap();
    assert_eq!(ts2, 200);
    assert_eq!(reopened.doc_count(), 6_000);
    assert_eq!(reopened.search("quantum", None, 10).unwrap().total_hits, 2);
    assert_eq!(reopened.search("oled", None, 10).unwrap().total_hits, 599);
    assert!(
        !reopened
            .search("aether", None, 10)
            .unwrap()
            .matched
            .contains(4242)
    );
    assert_eq!(
        reopened.search("RZ-09-006001", None, 5).unwrap().total_hits,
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
    let mut dict_cache: Vec<Option<Vec<u32>>> = vec![None; 31];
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
            let got = candidate.search(q, None, 20).unwrap();
            let exp = expected.search(q, None, 20).unwrap();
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
        let got = idx.search(q, filt, limit).unwrap();
        let (top_k_hits, top_k_docs, top_k_typo) = idx.search_top_k(q, filt, limit).unwrap();
        assert_eq!(
            top_k_hits, got.total_hits,
            "search_top_k total_hits for {q:?}"
        );
        assert_eq!(top_k_docs, got.top_docs, "search_top_k top_docs for {q:?}");
        assert_eq!(
            top_k_typo, got.used_typo_fallback,
            "search_top_k typo for {q:?}"
        );

        let (resolved, _) = idx
            .resolve_query_tokens(q, true)
            .unwrap()
            .expect("resolved");
        let brute = wand::score_top_k_brute_force(
            &got.matched,
            &resolved,
            idx.doc_count,
            idx.total_doc_len,
            &idx.doc_lengths,
            limit,
        );
        assert_eq!(
            got.top_docs, brute,
            "Block-Max WAND must be bit-identical to brute-force BM25 for {q:?}"
        );
    }

    // Verify high-doc_id shortest title hits (> 49_990) actually dominate top-K for `"pro"`!
    let r_pro = idx.search("pro", None, 10).unwrap();
    assert_eq!(r_pro.total_hits, 49_999);
    assert!(
        r_pro.top_docs[0].0 >= 49_990,
        "expected shortest high-doc_id title hit at rank 0, got {:?}",
        r_pro.top_docs[0]
    );
    // Explicit `*` expands exact + prefix (`pro` + `prograde`, `processor`, `projector`, `protective`).
    let r_exact = idx.search("pro", None, 0).unwrap();
    let r_star = idx.search("pro*", None, 0).unwrap();
    assert!(r_star.total_hits >= r_exact.total_hits);
}

#[test]
fn explicit_prefix_star_vs_exact_match() {
    let mut idx = FtsIndex::new();
    idx.insert_doc(1, "MacBook Pro", "laptop");
    idx.insert_doc(2, "Protective Case", "silicone");
    idx.insert_doc(3, "4K Projector", "cinema");

    // Exact `"pro"` matches only doc 1 (no spurious prefix pollution).
    let r_exact = idx.search("pro", None, 10).unwrap();
    assert_eq!(r_exact.total_hits, 1);
    assert_eq!(r_exact.top_docs[0].0, 1);

    // Explicit `"pro*"` matches exact + prefix terms (docs 1, 2, 3), ranking exact doc 1 first.
    let r_star = idx.search("pro*", None, 10).unwrap();
    assert_eq!(r_star.total_hits, 3);
    assert_eq!(r_star.top_docs[0].0, 1);

    // Partial word `"proj"` (no exact match) still auto-expands to `"projector"`.
    let r_partial = idx.search("proj", None, 10).unwrap();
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
        let r = lazy.search(q, None, 10).unwrap();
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
    let r_delta = lazy.search("quantm", None, 5).unwrap();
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
        broken.search("laptop", None, 10),
        Err(Error::StorageCorrupted { .. })
    ));
    assert!(matches!(
        broken.search_top_k("laptop", None, 10),
        Err(Error::StorageCorrupted { .. })
    ));
    assert!(matches!(
        broken.search("lap*", None, 10),
        Err(Error::StorageCorrupted { .. })
    ));
    assert!(matches!(
        broken.search("laptp", None, 10),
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
    let r = decoded.search("laptop", None, 10).unwrap();
    assert_eq!(r.total_hits, 2);
    assert!(r.matched.contains(1));
    assert!(r.matched.contains(high_id));
    assert_eq!(
        decoded.search("omega", None, 10).unwrap().top_docs[0].0,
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
            .search_with_overlay(q, None, 2, &affected, &overlay)
            .unwrap();
        let exp = expected.search(q, None, 2).unwrap();
        assert_eq!(got.total_hits, exp.total_hits, "total_hits for {q:?}");
        assert_eq!(got.matched, exp.matched, "matched for {q:?}");
        assert_eq!(got.top_docs, exp.top_docs, "top_docs for {q:?}");
        assert_eq!(
            got.used_typo_fallback, exp.used_typo_fallback,
            "typo for {q:?}"
        );
        let (tk_hits, tk_docs, tk_typo) = live
            .search_top_k_with_overlay(q, None, 2, &affected, &overlay)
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

    assert_eq!(idx.search("movie", None, 10).unwrap().total_hits, 1);
    assert_eq!(idx.search("movies", None, 10).unwrap().total_hits, 1);
    assert_eq!(idx.search("cookie", None, 10).unwrap().total_hits, 1);
    assert_eq!(idx.search("cookies", None, 10).unwrap().total_hits, 1);
    assert_eq!(idx.search("series", None, 10).unwrap().total_hits, 1);
    assert_eq!(idx.search("species", None, 10).unwrap().total_hits, 1);

    // Explicit prefix `teles*` must match ONLY `telescope` (doc 3), NOT `television` (doc 4).
    let r_teles = idx.search("teles*", None, 10).unwrap();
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
        let r = idx.search(q, None, 10).unwrap();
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
            let r = idx.search(query, None, 10).unwrap();
            assert_eq!(r.total_hits, 1, "{name}: query {query:?}");
            assert_eq!(r.top_docs[0].0, expected_doc, "{name}: query {query:?}");
        }
    }
}
