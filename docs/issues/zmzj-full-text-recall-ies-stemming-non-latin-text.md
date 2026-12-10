---
id: ISS-zmzj
title: "Full-text recall: -ies stemming, explicit prefix stemming, Turkish İ folding, and non-Latin tokenization"
status: done
priority: P1
milestone: MS-0019
depends: []
split-from: ISS-w2e6
created: 2026-12-09
closed: 2026-12-10
---

# ISS-zmzj — Full-text recall: -ies stemming, explicit prefix stemming, Turkish İ folding, and non-Latin tokenization

## Goal

Fix the full-text tokenizer and stemmer recall bugs reproduced by Fable
([finding B4](../reviews/2026-12-09-fable.md)) and Carbon
([finding D10](../reviews/2026-12-09-carbon.md)) (the in-transaction `bm25()` top-K under-fill is
tracked in P0 `ISS-ky3t`):

- **`-ies -> y` over-stemming:** `"movies"` -> `"movy"`, `"cookies"` -> `"cooky"`, `"series"` ->
  `"sery"`, so singular queries `"movie"` / `"cookie"` fail exact, prefix, and edit-distance-1
  matching (0 hits).
- **Explicit prefix stemming:** prefix queries (`foo*`) are stemmed before prefix lookup, breaking
  expected prefix matches.
- **Unicode / non-Latin folding:** `fold_char` maps lowercase Turkish `'ı'` (`U+0131`) while
  dropping uppercase `'İ'` (`U+0130`, splitting `"İstanbul"` into `["stanbul"]`), and drops all
  non-Latin scripts (Cyrillic, Greek, Arabic, CJK) silently to zero tokens. Preserve Unicode
  alphanumeric tokens across scripts (or document an explicit supported-script contract if CJK
  segmentation is out of scope, while still tokenizing Cyrillic/Greek/Arabic/Turkish cleanly).

When this closes: index and query forms agree on `-ies` words and explicit prefixes (verified by
an independent word-list oracle), Turkish `'İ'` folds cleanly, non-Latin alphabetic scripts are
tokenized (and any CJK boundary is explicitly documented in `README.md`), with fast-tier tests.

## Outcome

- **`-ies` stemming recall (`crates/rizzdb-index/src/fts/tokenize.rs`):**
  - Preserved invariant `-ies` nouns (`series`, `species`, `miniseries`, `subspecies`, `timeseries`,
    `rabies`, …) unchanged.
  - Added sorted binary-searched `IE_PLURALS` (`movies` → `movie`, `cookies` → `cookie`,
    `hoodies` → `hoodie`, `calories` → `calorie`, …) plus 4-letter `Cies` (`ties` → `tie`,
    `pies` → `pie`) so `-ie` + `s` plurals drop `-s` instead of over-stemming to `-y`, while
    consonant+`y` plurals (`batteries` → `battery`, `categories` → `category`) keep stemming to `-y`.
- **Unstemmed explicit prefixes (`tokenize_query`):**
  - Stopped stemming tokens marked with an explicit `'*'` suffix so prefix queries such as
    `teles*`, `movie*`, `cooki*`, `seri*`, and `series*` match the exact indexed prefix rather than
    an over-stemmed form.
- **Turkish `'İ'` & non-Latin Unicode tokenization (`tokenize.rs`, `README.md`):**
  - Added `'İ'` (`U+0130`) → `'i'` and `'ẞ'` (`U+1E9E`) → `'s'` to Latin diacritic folding and
    skipped combining diacritical marks (`U+0300..=U+036F`) without breaking tokens (handling NFD
    text like `"Cafe\u{0301}"`).
  - Preserved all other `char::is_alphanumeric()` Unicode scripts (Cyrillic, Greek, Arabic,
    whitespace-delimited CJK, …) in lowercased UTF-8 across `tokenize`, `tokenize_query`, and
    `TokenizeScratch::tokenize_field`, and extended `within_edit_distance_one` with a Unicode
    scalar fallback beyond its ASCII fast path.
  - Documented the whitespace-delimited CJK tokenization boundary explicitly in `README.md`.
- **Verification:** Added fast-tier unit tests (`ies_stemming_word_list_oracle_and_explicit_prefix_no_overstem`
  and `turkish_dotted_i_nfd_diacritics_and_non_latin_unicode_roundtrip` across in-memory,
  `FtsBulkBuilder`, decoded, and lazy disk `.fts` readers); verified via
  `scripts/check-closeout.py --changed` and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`.
