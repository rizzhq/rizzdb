# Decision Log

Scope cuts, accepted misses, and user decisions from post-P3 development onward.
Historical P0–P3 decisions are archived in [archive/p1-decision-log.md](archive/p1-decision-log.md)
and [archive/p2-decision-log.md](archive/p2-decision-log.md) (rows 1–136).

| # | Date | Topic | Decision |
| --- | --- | --- | --- |
| 1 | 2026-12-01 | `rizzdb-events` boundary | Extracted experimental `EventStore` / cohort analytics + HTTP/1.1 server out of `rizzdb-txn` into standalone `crates/rizzdb-events`; kept core primitives (`DataType::Bytes`, `PBitmap` set algebra) in `rizzdb-core` / `rizzdb-index`. |
| 2 | 2026-12-01 | Roadmap format | Single-source-of-truth `Status overview` table with sequential `#N` IDs, `Priority` (`P1`/`P2`/`P3`), and binary+active statuses (`Planned`/`In progress`/`Done`; no `Partial`). |
| 3 | 2026-12-01 | Demo E-shop deployment | Self-contained Rust web app (`crates/rizzdb-demo-shop`) with pre-seeded DB in multi-stage `Dockerfile` for Google Cloud Run scale-to-zero (`--min-instances=0 --max-instances=1`). |
