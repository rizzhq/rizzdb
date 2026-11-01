//! Transactions for NexDB (ADR 0003, 0005, 0006): the multi-version row store, the serialized
//! commit section on top of the durable layer, snapshot pins and version GC.

pub mod registry;
mod sync;

pub use registry::{SnapshotPin, SnapshotRegistry};
