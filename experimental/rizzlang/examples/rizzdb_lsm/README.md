# Simplified `rizzdb-lsm` Port in RizzLang (Pruned Core)

This directory translates four representative modules from `crates/rizzdb-lsm/src/` into the
pruned RizzLang core (see [`DESIGN.md`](../../DESIGN.md)): no global heap, lock-free pull-based
`MemoryArbitrator`, stack-only `linear` guards, monomorphic `with` capabilities, decidable range
refinements, `#![forbid(effect_panic)]`, `#![forbid(recursion)]`, and zero-copy packed wire
layouts.

## Modules

| File | Rust counterpart | Core RizzLang primitives demonstrated |
| --- | --- | --- |
| [`cache.rz`](cache.rz) | `crates/rizzdb-lsm/src/cache.rs` | 128 KiB relocatable slabs + two-level slot indirection, large-object tier, slab-accounted metadata, byte-budgeted compaction, pin-skipping LRU eviction, lock-free watermark shrink (zero `arb -> shard` callback / zero deadlock) |
| [`bloom.rz`](bloom.rz) | `crates/rizzdb-lsm/src/bloom.rs` | Zero-copy 9-byte `BloomHeader`, fixed-point `probes_for`, decidable range refinements eliminating bounds checks (`no_panic`), honest scalar double hashing, explicit `PoolId` |
| [`run.rz`](run.rz) | `crates/rizzdb-lsm/src/run.rs` | Exact 32-byte `RunHeader` (Format 4 CRC) and 64-byte `RunFooter` with `const` size assertions, buffered `io_uring` via stack-only `linear IoBatch<N>` with up-front slab reservation and out-of-order CQE reaping |
| [`flush.rz`](flush.rz) | `crates/rizzdb-lsm/src/flush.rs` | Move typestate `FlushJob::step(self) -> StepOutcome` + stack-only `linear FailedFlush::retire(self)` (zero orphan leaks), full-key equality, oversized-entry block path, `sync_dir`, offline-verifiable MVCC drop rule |
