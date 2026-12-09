---
id: ISS-zmzj
title: "Full-text recall: -ies stemming, explicit prefix stemming, Turkish İ folding, and non-Latin tokenization"
status: planned
priority: P1
milestone: MS-0019
depends: []
split-from: ISS-w2e6
created: 2026-12-09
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
