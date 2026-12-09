---
id: ISS-0145
title: "Delta-of-delta timestamp and metric encoding with Zstd compression for OTel tables"
status: done
priority: P2
milestone: MS-0016
depends: [ISS-0135]
created: 2026-12-07
adrs: [ADR-0034, ADR-0014]
closed: 2026-12-09
---

# ISS-0145 — Delta-of-delta timestamp and metric encoding with Zstd compression for OTel tables

## Goal

- In Probe D1 ([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)), `rizzdb-otel`
  uses ~`138 B/rec` non-WAL (`10.5 MiB` for 80k records, `42.6 MiB` with WAL) vs DuckDB
  `26.4 B/rec` (`2.01 MiB`, 5.2× smaller) and ClickHouse `45.8 B/rec` (`3.50 MiB`, 3.0× smaller).
- Reference: `refs/victoriametrics/lib/encoding/nearest_delta2.go`,
  `refs/victoriametrics/lib/encoding/float.go`, `refs/victoriametrics/lib/mergeset/encoding.go`.
- When closed: column storage adds delta-of-delta encoding for monotonic timestamps (`start_ns`,
  `timestamp_ns`), Gorilla/Zstd compression for `Float64` metric columns, and combines with
  `ISS-0135`/`ISS-0136` to bring OTel non-WAL storage density below `50 B/rec`.

## Behavior

1. **Pure-Rust blocked time-series column encodings (`crates/rizzdb-lsm/src/encoding/ts_codecs.rs`, `ADR-0034`, `ADR-0050`):**
   - `Encoding::Delta2 = 10` (`PhysicalType::I64`, `q >= 3`): 128-value blocked second-difference
     (delta-of-delta) encoding with `FOR_u64(n_blocks + 1)` block offsets, ZigZag bit-packing per
     block, zero-allocation exact length estimator (`delta2_encoded_len`), O(1) random access,
     fast block-wise `decode_range`, vectorized `select_i64`, and full G7/G12/G13 validation.
   - `Encoding::FloatXor = 11` (`PhysicalType::F64`, `q >= 2`): 128-value blocked Gorilla/Chimp
     MSB-first XOR bitstream encoding with `FOR_u64(n_blocks + 1)` block offsets, zero-allocation
     exact length estimator (`float_xor_encoded_len`), canonical float checks (G12), exact padding
     checks (G7), and zone verification (G13).
   - Zero new C or external dependencies (preserving `ADR-0050`).
2. **Format 4 delta-compressed key & ordered-index runs (`crates/rizzdb-lsm/src/run/`, `ADR-0014`):**
   - `ENTRIES_DELTA_FORMAT = 4` for `Tree::Keys` and `Tree::Index`: separates the trailing 8-byte
     `RowId` from the index tuple prefix before prefix compression and zigzag-delta-encodes both
     owner sequences and commit timestamps before LZ4 compression, while keeping full backward
     read compatibility with Format 0 and Format 3 runs.
3. **OTel secondary index hygiene (`crates/rizzdb-otel/src/schema.rs`):**
   - Drops unused `idx_otel_metrics_time` (column scans with `timestamp_ns` zone maps and
     `idx_otel_metrics_name_time` cover all metric queries) and trims the redundant trailing `id`
     column from `idx_otel_spans_time (start_ns)` and `idx_otel_metrics_name_time (name, timestamp_ns)`.

## Tests

- `crates/rizzdb-lsm/src/encoding/tests/codecs_and_json.rs`: `delta2_and_float_xor_round_trip_select_and_corruption_rules`
  (400-row multi-block timestamps & floats, NULL-mixed with `i64::MIN`/`i64::MAX`/`NaN`/`±inf`,
  random access, gather, multi-step `select_i64` + `FusedCheck`, and exhaustive single-byte flip
  corruption checks across every payload byte).
- `crates/rizzdb-lsm/src/encoding/tests/mod.rs`: randomized `writer_chooses_the_smallest_encoding`,
  `round_trip_every_encoding`, and corruption property suites cover `Delta2` and `FloatXor`.
- `crates/rizzdb-lsm/tests/fast/run_format.rs`: Format 4 round-trip, backward Format 0/3 read
  compatibility, and `Block::decode_v4_owned` totality fuzzing over arbitrary corrupted buffers.
- Probe D1 (`rizzdb-experiment otel-probe`): verify non-WAL density `< 50 B/rec` without
  regressing `overview` p50 `< 8 ms` or ingest targets.

## Outcome

- Implemented pure-Rust zero-dependency `Encoding::Delta2` (byte 10) and `Encoding::FloatXor`
  (byte 11) in `crates/rizzdb-lsm/src/encoding/`, plus backward-compatible Format 4 (`header[17] = 4`)
  delta-compressed key/ordered-index runs in `crates/rizzdb-lsm/src/run/`, and trimmed redundant
  OTel secondary indexes in `crates/rizzdb-otel/src/schema.rs`.
- **Probe D1 release verification (`testing: off`, 80k records):**
  - `non_wal` storage density: `138 B/rec` (audit) / `75.1 B/rec` (post-FSST) → **`46.6 B/rec` (`3.56 MiB`)** (**2.96× smaller** than audit, beating `< 50 B/rec` target and near ClickHouse `45.8 B/rec`).
  - Total disk (including WAL): `42.6 MiB` → **`5.56 MiB`** (**7.66× smaller**).
  - `ingest (spans / logs / metrics)`: **`54,166 / 49,969 / 87,648 rec/s`** (also improved logs & metrics throughput from index hygiene).
  - `overview p50`: **`7.315 ms`** (`< 8 ms`, no regression); `error_traces`: `6.964 ms`; `metrics_rollup`: `6.775 ms`.
- **ADRs amended:** `ADR-0014`, `ADR-0034`. `README.md` updated.

