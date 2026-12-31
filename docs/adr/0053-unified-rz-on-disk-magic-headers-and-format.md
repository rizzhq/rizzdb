# ADR-0053 — Unified RZ* on-disk magic headers and format generation D

- **Status:** accepted
- **Created:** 2026-12-09
- **Related:** updates magic prefixes and format generation from [ADR-0018](0018-wal-v2-manifest-v2-and-io.md), [ADR-0036](0036-manifest-edit-log.md), [ADR-0046](0046-persistent-full-text-indexes-and-lazy-disk.md), and [ADR-0049](0049-json-dynamic-subcolumns-sql-path-expressions-and.md).

## Context

After the project rename from `nexdb` to `rizzdb` (2026-11-30), core on-disk files kept pre-rename
`NX*` header and footer magics (`NXMAN\0\0\x08`, `NXWAL\0\0\x06`, `NXSYS\0\0\x01`, `NXTBL\0\0\x01`,
`NXRUN\0\0\x01`, `NXIDX\0\0\x02`, `NXLOST\0\x01`, `NXFT`, `NXRF`), while newer index files diverged
(`RZFTS004` with ASCII version digits plus a duplicate `u32` version; 4-byte `RJBM` missing `Z`
plus a `u32` version). Unifying every binary header and footer under one `RZ*` convention while the
engine is still pre-1.0 eliminates naming drift and gives every file type one predictable binary
signature.

## Decision

1. **One on-disk magic convention (`RZ*`).** Every binary file starts with an 8-byte header magic
   of the form `RZ` + 3–4 uppercase ASCII tag bytes + `\0` padding + 1-byte format version at
   offset 7. Every 4-byte footer magic is `RZ` + 2 uppercase ASCII bytes (or repeats the 8-byte
   header magic):

   | File / Footer | Magic | Format |
   | --- | --- | --- |
   | Manifest (`MANIFEST-<n:020>`) | `RZMAN\0\0\x09` | Format 9 (generation D; body/edits unchanged from v8) |
   | WAL segment (`wal-<ts:020>.log`) | `RZWAL\0\0\x07` | Segment format 7 (layout/payload v6 unchanged) |
   | System (`<id:020>.sys`) | `RZSYS\0\0\x01` | Common 16B envelope + 32B `SmallFooter` (`RZFT`) |
   | Table (`<id:020>.tbl`) | `RZTBL\0\0\x01` | Common 16B envelope + 32B `SmallFooter` (`RZFT`) |
   | LSM Run (`<id:020>.run`) | `RZRUN\0\0\x01` | 32B run header + 64B run footer (`RZRF`) |
   | Bitmap index (`<id:020>.idx`) | `RZIDX\0\0\x02` | Common 16B envelope + 32B `SmallFooter` (`RZFT`) |
   | Loss report (`lost-*.report`/`.done`) | `RZLOST\0\x01` | Report body + 4B CRC-32C |
   | FTS index (`fts-<id:08>.fts`) | `RZFTS\0\0\x04` | 12B header + 76B footer repeating `RZFTS\0\0\x04` |
   | JSON bitmap (`jbm-<id:08>.jbm`) | `RZJBM\0\0\x01` | 16B header (`magic[8] \| persisted_ts: u64`) + 4B CRC-32C |

2. **Safe refusal of pre-rename `NX*` databases.** Keeping manifest format monotonic (`8 → 9`) and
   WAL segment format monotonic (`6 → 7`) preserves `found < expected` ordering:
   - `ManifestV2::decode_outcome` recognizes legacy `NXMAN\0\0` (format byte `1..=8`, or `0` with
     valid CRC) as `Error::UnsupportedFormat { found, expected: 9 }` — never falling back and
     making `bootstrap()` return `Error::DatabaseExists` instead of deleting files.
   - `wal::classify` recognizes legacy `NXWAL\0\0` (P0 byte `1`, or `2..=6` with valid 28-byte
     header CRC) as `Error::UnsupportedFormat { found, expected: 7 }`, and `holds_data` treats them
     as non-empty.
   - Derived `.fts` and `.jbm` caches with legacy `RZFTS004`/`RJBM` magics fail validation and
     automatically rebuild from authoritative storage on open ([ADR-0046](0046-persistent-full-text-indexes-and-lazy-disk.md), [ADR-0049](0049-json-dynamic-subcolumns-sql-path-expressions-and.md)).

## Alternatives considered

- **Reset manifest/WAL format bytes to `\x01`:** breaks `found < expected` comparisons against
  legacy `NXMAN\0\0\x08` / `NXWAL\0\0\x06` without mapping legacy formats to synthetic version 0.
- **Keep `NX*` forever:** leaves permanent pre-rename branding across every storage file and two
  inconsistent conventions (`NX*` vs `RZ*`/`RJ*`) in the same database directory.
- **Dual-read old `NX*` databases:** violates the project's pre-1.0 no-migration policy ([ADR-0036](0036-manifest-edit-log.md)
  decision 7) and doubles format test matrices.

## Consequences

- **Easier:** Every file in a RizzDB data directory is self-identifying under `RZ*` with a single
  offset-7 version byte convention; old `NX*` directories are rejected safely without data loss.
- **Harder:** Existing local or cached `NX*` databases cannot be opened in place and must be
  re-seeded or recreated (deployed demo images re-seed at Docker build time).
- **Revisit:** Only when introducing a new file kind (must follow `RZ<TAG>\0...<ver:u8>`) or when
  1.0 backward-compatibility guarantees begin.

## Amendments

### 2026-12-18

Per [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md), retiring `Tree::Keys` / `LsmEntry::keys` and adding `TableDef::primary_key_index` bumps the manifest magic to `MANIFEST_V10_MAGIC` (`RZMAN\0\0\x0a`), WAL segment format to `9` (`RZWAL\0\0\x09`), and WAL record payload format to `8`. Older directories are refused cleanly with `UnsupportedFormat`.

### 2026-12-28

Extended `RZ*` envelope unification, header/frame CRC coverage, and write-failure poisoning across
`.seg` files, temporary spill files, and `.run` files:

1. **Segmented index containers (`.seg`, `RZSEG\0\0\x01` / `RZSF`):**
   - `SegWriter` poisons itself on any failed `append`/`sync` or length overflow so partially
     written segments can never be finalized.
   - `SegWriter::finish` writes canonical `footer.flags = [family.tag(), is_base as u8, 0, 0]` for
     all three families (`Bitmap`, `JsonBitmap`, `Fulltext`), and `validate_segment_envelope`
     verifies `footer.flags`, `row_count`, and `max_ts` centrally before family-specific decoding.
   - All three `.seg` families (`bitmap`, `json_bitmap`, `fulltext`) share `put_seg_meta_header` /
     `get_seg_meta_header` (enforcing expected `version`, `family`, `(IndexId, TableId)`, and
     `is_base`), `put_seg_meta_ts_range` / `get_seg_meta_ts_range` (enforcing `min_ts <= max_ts`
     and `lower_ts <= max_ts`), and `verify_seg_ref_matches`, backed by compile-time `offset_of!`
     and size layout assertions.
2. **Temporary spill files (`RZSPLQ\0\x01`, `RZSPLT\0\x01`, `RZSPLI\0\x01`):**
   - Query operator spills (`SpillFile`, `RZSPLQ\0\x01`), transaction spills (`SpillRun`,
     `KeySpillRun`, `IdSpillBuffer`, `RowSpillBuffer`, `RZSPLT\0\x01`), and chunked LSM index
     spills (`IndexSpillFile`, `RZSPLI\0\x01`) all start with an 8-byte `RZ*` magic header,
     include frame length (and `row_count` for `SpillFile`) in their per-frame CRC-32C, and poison
     their writers on any failed append.
3. **LSM run headers (`.run`, `RZRUN\0\0\x01`):**
   - Bytes `28..32` of the 32-byte `.run` header now carry the non-zero CRC-32C (`run_header_crc`)
     over bytes `0..28` for **all** formats (`0`, `2`, `3`, and `4`), enforced unconditionally by
     `RunHandle::open_format`.
