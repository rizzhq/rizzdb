# Experimental Crates

This directory contains exploratory, use-case-specific crates that are **not part of the
production `rizzdb` library or `rizzdb-server` binary**:

- **[`rizzdb-events`](rizzdb-events/)** — `bitmapist`-style roaring-bitmap event and retention-cohort analytics
  layered over RizzDB.
- **[`rizzdb-otel`](rizzdb-otel/)** — Self-contained OpenTelemetry (OTLP/HTTP JSON) observability backend and
  Monitoring UI built on column-primary RizzDB tables.
- **[`rizzdb-pipeline-proto`](rizzdb-pipeline-proto/)** — Prototype of the pull and push operator interfaces (scan, filter,
  hash aggregate, hash join) and the benchmark that chose between them ([ADR-0078](../docs/records/adr/0078-physical-execution-is-push-pipelines-of-sources.md)).
- **[`rizzdb-bitmap-proto`](rizzdb-bitmap-proto/)** — Prototype of a bitmap index made of immutable pieces (segments, or one
  per data run) and the benchmark against the resident index ([ADR-0083](../docs/records/adr/0083-derived-indexes-are-manifest-registered-segments.md)).
- **[`rizzdb-http`](rizzdb-http/)** — Minimal zero-dependency HTTP/1.1 transport shared by the experimental
  services and legacy embedded demo.
- **[`rizzlang`](rizzlang/README.md)** — Focused database-language design study (pruned Rust subset
  for OOM-free bounded memory, static capabilities, stack-only linear guards, and zero-copy wire
  layouts), simplified `rizzdb-lsm` `.rz` port, and runnable Phase-B [`slab-cache`](rizzlang/slab-cache/)
  prototype benchmarking 128 KiB relocatable slabs and lock-free RAM handover against `BlockCache`.

## Quality & CI Policy

- Production core crates (`rizzdb`, `rizzdb-server`, and engine internals under [`crates/`](../crates/)) **must
  never depend on [`experimental/`](./)** (enforced by `cargo xtask check-disallowed`).
- CI verifies compilation via `cargo check --manifest-path experimental/Cargo.toml --all-targets`
  so experimental crates stay buildable as core APIs evolve, without gating core pushes on full
  experimental test matrices, fuzzing, or strict doc/lint bars.
