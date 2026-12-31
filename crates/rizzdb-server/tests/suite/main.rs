//! Consolidated `suite` integration test binary for `rizzdb-server`.
#![allow(clippy::disallowed_methods)]

mod enum_pgwire;
mod fuzz_corpus;
mod implicit_txn;
mod memory_pressure;
mod on_index_pgwire;
mod pg_compat_diffs;
mod pgwire_basic;
mod pgwire_extended;
mod pgwire_prepare;
mod pgwire_vortex;
mod row_locks;
mod runtime_ops;
mod sqlstate_doc_parity;
