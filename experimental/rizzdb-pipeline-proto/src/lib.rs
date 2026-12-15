//! Prototype of the two candidate operator interfaces of the target architecture: a pull tree
//! (`next()` on the root) and push pipelines (a source drives transforms into a sink), with a
//! scan, a filter, a hash aggregate and a hash join in each, over the engine's column batches.
//! Both models share every kernel in [`kernels`], so a measured difference is the interface's.
//!
//! Not production code: no memory accounting, no cancellation, integer and text keys only.

pub mod kernels;
pub mod pull;
pub mod push;
pub mod queries;
pub mod source;

use std::sync::Arc;

use rizzdb_core::Column;

/// Rows by column. Columns are shared, so passing a chunk on or keeping it costs no copy.
#[derive(Clone, Debug)]
pub struct Chunk {
    /// Equally long columns.
    pub cols: Vec<Arc<Column>>,
    /// Number of rows.
    pub len: usize,
}

impl Chunk {
    /// A chunk of owned columns of `len` rows.
    pub fn new(cols: Vec<Column>, len: usize) -> Self {
        Self {
            cols: cols.into_iter().map(Arc::new).collect(),
            len,
        }
    }
}
