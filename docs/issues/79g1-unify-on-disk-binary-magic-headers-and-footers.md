---
id: ISS-79g1
title: "Unify on-disk binary magic headers and footers under RZ* prefix"
status: done
priority: P2
depends: []
created: 2026-12-09
adrs: [ADR-0053]
closed: 2026-12-09
---

# ISS-79g1 — Unify on-disk binary magic headers and footers under RZ* prefix

## Goal

After the rename from `nexdb` to `rizzdb`, the core storage layer (`rizzdb-log`, `rizzdb-lsm`,
`.idx`) still writes legacy `NX*` on-disk magic headers/footers (`NXMAN`, `NXWAL`, `NXSYS`,
`NXTBL`, `NXRUN`, `NXIDX`, `NXLOST`, `NXFT`, `NXRF`), while newer persisted index formats use
divergent prefixes and layouts (`RZFTS004` + redundant `u32` version for `.fts`, 4-byte `RJBM` +
`u32` version for `.jbm`).

When closed:
- Every on-disk binary file header uses one unified 8-byte convention (`RZ<TAG>\0...<ver:u8>`):
  `RZMAN\0\0\x09` (manifest v9), `RZWAL\0\0\x07` (WAL segment v7), `RZSYS\0\0\x01`,
  `RZTBL\0\0\x01`, `RZRUN\0\0\x01`, `RZIDX\0\0\x02`, `RZLOST\0\x01`, `RZFTS\0\0\x04`, and
  `RZJBM\0\0\x01`.
- Every 4-byte footer magic uses `RZ*`: `RZFT` (small files) and `RZRF` (LSM runs).
- Pre-rename `NXMAN\0\0` (formats 1–8) and `NXWAL\0\0` (formats 1–6) databases are explicitly
  refused with `Error::UnsupportedFormat` on `open()` and `Error::DatabaseExists` on `create()` /
  `bootstrap()` (never treated as torn or deleted).
- Stale `RZFTS003` / `v3` helper names and doc comments in `rizzdb-index/src/fts` are cleaned up.
- Documented in `ADR-0053`, verified across full workspace tests and closeout checks.

## Outcome

Unified every on-disk binary header and footer across `rizzdb-log`, `rizzdb-lsm`, and
`rizzdb-index` under the `RZ*` prefix (`ADR-0053`, format generation D):
- 8-byte header magics (`RZ<TAG>\0...<ver:u8>`): `RZMAN\0\0\x09` (manifest v9), `RZWAL\0\0\x07`
  (WAL segment v7), `RZSYS\0\0\x01`, `RZTBL\0\0\x01`, `RZRUN\0\0\x01`, `RZIDX\0\0\x02`,
  `RZLOST\0\x01`, `RZFTS\0\0\x04`, and `RZJBM\0\0\x01` (16B header: `magic[8] | persisted_ts`).
- 4-byte footer magics: `RZFT` (`SmallFooter`) and `RZRF` (`RunFooter`).
- Preserved safe refusal of pre-rename `NXMAN\0\0` (formats 0–8) and `NXWAL\0\0` (formats 1–6)
  databases (`Error::UnsupportedFormat` on `open`, `Error::DatabaseExists` on `create`/`bootstrap`,
  never deleting or treating legacy DBs as torn), and added unit/integration coverage for legacy
  `NXMAN`, `NXWAL`, `RZFTS004`, and `RJBM` rejection.
- Cleaned up stale `RZFTS003` / `write_v3_*` helper names and doc comments in
  `crates/rizzdb-index/src/fts/`.
