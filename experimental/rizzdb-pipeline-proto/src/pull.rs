//! The pull model: every operator is asked for its next chunk and asks its child.

use rizzdb_core::Result;

use crate::Chunk;
use crate::kernels::{AggSpec, AggState, GroupKey, JoinTable, Pred, gather};
use crate::source::Source;

/// A pull operator.
pub trait PullOp {
    /// The next non-empty chunk, `None` at the end.
    fn next(&mut self) -> Result<Option<Chunk>>;
}

/// A leaf: the chunks of a source.
pub struct Scan<S: Source>(pub S);

impl<S: Source> PullOp for Scan<S> {
    fn next(&mut self) -> Result<Option<Chunk>> {
        self.0.next_chunk()
    }
}

/// The rows a predicate holds for, projected to `keep`.
pub struct Filter<'a> {
    /// Input.
    pub child: Box<dyn PullOp + 'a>,
    /// The predicate.
    pub pred: Pred,
    /// The columns to pass on.
    pub keep: Vec<usize>,
}

impl PullOp for Filter<'_> {
    fn next(&mut self) -> Result<Option<Chunk>> {
        while let Some(chunk) = self.child.next()? {
            let sel = self.pred.select(&chunk);
            if !sel.is_empty() {
                return Ok(Some(gather(&chunk, &sel, &self.keep)));
            }
        }
        Ok(None)
    }
}

/// A hash join: the build child is drained at the first call, then the probe child streams.
pub struct HashJoin<'a> {
    /// Build side.
    pub build: Box<dyn PullOp + 'a>,
    /// Probe side.
    pub probe: Box<dyn PullOp + 'a>,
    /// Key and payload columns of the build side.
    pub build_cols: (usize, Vec<usize>),
    /// Key and passed-on columns of the probe side.
    pub probe_cols: (usize, Vec<usize>),
    /// The built table.
    pub table: Option<JoinTable>,
}

impl PullOp for HashJoin<'_> {
    fn next(&mut self) -> Result<Option<Chunk>> {
        if self.table.is_none() {
            let mut table = JoinTable::default();
            while let Some(chunk) = self.build.next()? {
                table.add(&chunk, self.build_cols.0, &self.build_cols.1);
            }
            table.seal();
            self.table = Some(table);
        }
        let table = self.table.as_ref().expect("built above");
        while let Some(chunk) = self.probe.next()? {
            let out = table.probe(&chunk, self.probe_cols.0, &self.probe_cols.1);
            if out.len > 0 {
                return Ok(Some(out));
            }
        }
        Ok(None)
    }
}

/// Drains `child` into a hash aggregate and returns its groups.
pub fn aggregate(
    mut child: Box<dyn PullOp + '_>,
    spec: AggSpec,
) -> Result<Vec<(GroupKey, Vec<i128>)>> {
    let mut state = AggState::new(spec);
    while let Some(chunk) = child.next()? {
        state.update(&chunk);
    }
    Ok(state.finish())
}
