//! Transaction read paths over manifest-registered segmented bitmap indexes (`ADR-0083`, `ADR-0008`).

mod read;

pub(crate) use read::*;
pub use rizzdb_index::rep::IndexStats;
