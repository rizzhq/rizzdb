---
id: IS-hd59
title: "Unify .seg framing and validated Candidates codec, delete unmetered Roaring decode, and wire Resources in json_bitmap"
status: planned
priority: P1
milestone: MS-0049
depends: []
created: 2026-12-25
---

# IS-hd59 — Unify .seg framing and validated Candidates codec, delete unmetered Roaring decode, and wire Resources in json_bitmap

## Goal

Eliminate the 3× copy-pasted `.seg` framing divergence in `rizzdb-index` that caused Finding #4 in
[`2026-12-25-bars-baseline.md`](../reviews/2026-12-25-bars-baseline.md) (and pay down `index-fmt`'s
1,900 shared-shingle DRY hotspot ahead of `MS-0043` vector segments):

1. Extract a single shared `.seg` container/framing/writer/reader + single validated `Candidates`
   codec used by `bitmap.rs`, `json_bitmap.rs`, and `fulltext/{format,mod}.rs`, enforcing
   `rb.max() < 1 << 16` and strictly ascending `hi` in one place (fixing the `fulltext/mod.rs:1021`
   debug panic / release silent `doc_id` corruption bug).
2. Wire `TrackedRoaring` / `validate_and_deserialize_roaring_metered` into all production segment
   decoders and **delete** the unmetered `validate_and_deserialize_roaring` twin so callers cannot
   silently bypass memory accounting.
3. Thread `&Resources` (`check_cancel()` + `reserve()`) through `JsonBitmapSnapshot::match_range`
   and `clean_path_counts` (`segment/json_bitmap.rs:2780,2880`) and segment evaluators.
4. Patch inner posting/dict block CRCs in `fuzz_fts_bytes` so `fts_decoder` fuzzing reaches
   `decode_candidates` and add tight-pool / cancellation tests for `json_bitmap`.

## References

- `docs/records/reviews/2026-12-25-bars-baseline.md` (Finding #4).
