//! The push model: a pipeline is a source, stateless transforms and a sink. The driver takes a
//! chunk from the source and pushes it through; a blocking operator is the sink of one pipeline
//! and the source or a transform's shared state of the next. A pipeline runs on several threads
//! by giving each thread its own sink state and combining the states at the end.

use rizzdb_core::Result;

use crate::Chunk;
use crate::kernels::{AggSpec, AggState, GroupKey, JoinTable, Pred, gather};
use crate::source::{MemSource, Source};

/// A stateless step: a chunk in, at most one chunk out. Shared by every thread of a pipeline.
pub trait Transform: Sync {
    /// The output for `chunk`, `None` if no row is left.
    fn apply(&self, chunk: Chunk) -> Option<Chunk>;
}

/// The rows a predicate holds for, projected to `keep`.
pub struct Filter {
    /// The predicate.
    pub pred: Pred,
    /// The columns to pass on.
    pub keep: Vec<usize>,
}

impl Transform for Filter {
    fn apply(&self, chunk: Chunk) -> Option<Chunk> {
        let sel = self.pred.select(&chunk);
        (!sel.is_empty()).then(|| gather(&chunk, &sel, &self.keep))
    }
}

/// The probe of a hash join whose table an earlier pipeline built.
pub struct Probe<'a> {
    /// The built table.
    pub table: &'a JoinTable,
    /// Key and passed-on columns of the probe side.
    pub cols: (usize, Vec<usize>),
}

impl Transform for Probe<'_> {
    fn apply(&self, chunk: Chunk) -> Option<Chunk> {
        let out = self.table.probe(&chunk, self.cols.0, &self.cols.1);
        (out.len > 0).then_some(out)
    }
}

/// The end of a pipeline: a state per thread, combined into one result.
pub trait Sink: Sync {
    /// A thread's state.
    type Local: Send;
    /// What the pipeline produces.
    type Output;
    /// A fresh state for one thread.
    fn local(&self) -> Self::Local;
    /// Takes a chunk into a thread's state.
    fn consume(&self, local: &mut Self::Local, chunk: Chunk);
    /// Combines the threads' states.
    fn finish(&self, locals: Vec<Self::Local>) -> Self::Output;
}

/// A hash aggregate.
pub struct AggSink(pub AggSpec);

impl Sink for AggSink {
    type Local = AggState;
    type Output = Vec<(GroupKey, Vec<i128>)>;
    fn local(&self) -> AggState {
        AggState::new(self.0.clone())
    }
    fn consume(&self, local: &mut AggState, chunk: Chunk) {
        local.update(&chunk);
    }
    fn finish(&self, locals: Vec<AggState>) -> Self::Output {
        let mut it = locals.into_iter();
        let mut all = it.next().unwrap_or_else(|| self.local());
        for other in it {
            all.merge(other);
        }
        all.finish()
    }
}

/// The build side of a hash join: key and payload columns.
pub struct BuildSink(pub usize, pub Vec<usize>);

impl Sink for BuildSink {
    type Local = Vec<Chunk>;
    type Output = JoinTable;
    fn local(&self) -> Vec<Chunk> {
        Vec::new()
    }
    fn consume(&self, local: &mut Vec<Chunk>, chunk: Chunk) {
        local.push(chunk);
    }
    fn finish(&self, locals: Vec<Vec<Chunk>>) -> JoinTable {
        let mut table = JoinTable::default();
        for chunk in locals.iter().flatten() {
            table.add(chunk, self.0, &self.1);
        }
        table.seal();
        table
    }
}

fn push<S: Sink>(transforms: &[&dyn Transform], sink: &S, local: &mut S::Local, chunk: Chunk) {
    let mut chunk = chunk;
    for t in transforms {
        match t.apply(chunk) {
            Some(next) => chunk = next,
            None => return,
        }
    }
    sink.consume(local, chunk);
}

/// Runs a pipeline on the calling thread.
pub fn run<S: Sink>(
    mut source: impl Source,
    transforms: &[&dyn Transform],
    sink: &S,
) -> Result<S::Output> {
    let mut local = sink.local();
    while let Some(chunk) = source.next_chunk()? {
        push(transforms, sink, &mut local, chunk);
    }
    Ok(sink.finish(vec![local]))
}

/// Runs a pipeline on `threads` threads that take morsels from one source.
pub fn run_parallel<S: Sink>(
    source: &MemSource<'_>,
    transforms: &[&dyn Transform],
    sink: &S,
    threads: usize,
) -> S::Output {
    // A prototype measures plain threads; the engine's operators will run on its executor.
    #[allow(clippy::disallowed_methods)]
    let locals = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut local = sink.local();
                    while let Some(chunk) = source.next_morsel() {
                        push(transforms, sink, &mut local, chunk);
                    }
                    local
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|w| w.join().expect("a pipeline thread panicked"))
            .collect()
    });
    sink.finish(locals)
}
