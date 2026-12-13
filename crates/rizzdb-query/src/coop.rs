//! Physical-plan cooperative cancellation pass (`EnsureCooperative`) and runtime batch-boundary
//! cancellation wrappers (`CooperativeOp`, `CooperativeInput`).
//!
//! Modelled after DataFusion's `EnsureCooperative`: each physical operator declares its
//! [`SchedulingType`] (`Cooperative` vs `NonCooperative`) and [`EvaluationType`] (`Lazy` vs
//! `Eager`). [`EnsureCooperative::optimize`] walks a physical plan tree down-up and wraps every
//! leaf or eager-boundary node that is neither already cooperative nor under an unbroken
//! cooperative ancestor in a [`PhysicalNode::Cooperative`] wrapper. The pass is idempotent.

use rizzdb_core::{Batch, Result, ResultBatch};

use crate::budget::ExecCtx;
use crate::exec::{Input, Moves};
use crate::operators::Operator;

/// Whether a physical operator yields cooperatively to cancellation/deadlines on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchedulingType {
    /// Checks [`ExecCtx::check_cancel`] on every batch boundary.
    Cooperative,
    /// Does not guarantee cooperative cancellation checks; must be wrapped by [`EnsureCooperative`].
    NonCooperative,
}

/// Whether a physical operator pipelines batches lazily or buffers eagerly before emitting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvaluationType {
    /// Streams batches lazily from its children.
    Lazy,
    /// Consumes a child stream eagerly (e.g., `Sort`, `TopK`, `Aggregate`, `Join`), resetting
    /// cooperative ancestry for its children.
    Eager,
}

/// Scheduling and evaluation properties of a physical operator node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlanProperties {
    /// Cooperative scheduling capability.
    pub scheduling: SchedulingType,
    /// Lazy vs eager evaluation boundary.
    pub evaluation: EvaluationType,
}

/// Lightweight physical operator tree used by [`EnsureCooperative`] to enforce cooperative
/// cancellation boundaries across scans, streaming operators, and eager pipeline breakers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PhysicalNode {
    /// Storage or index scan leaf (`NonCooperative`, `Lazy`).
    Scan {
        /// Human-readable scan name for diagnostics / tests.
        name: &'static str,
    },
    /// Streaming filter + projection + optional limit (`NonCooperative`, `Lazy`).
    FilterProject {
        /// Upstream child plan.
        input: Box<PhysicalNode>,
    },
    /// Streaming bounded Top-K heap (`NonCooperative`, `Eager`).
    TopK {
        /// Upstream child plan.
        input: Box<PhysicalNode>,
    },
    /// Full sort pipeline breaker (`NonCooperative`, `Eager`).
    Sort {
        /// Upstream child plan.
        input: Box<PhysicalNode>,
    },
    /// Hash / streaming aggregate pipeline breaker (`NonCooperative`, `Eager`).
    Aggregate {
        /// Upstream child plan.
        input: Box<PhysicalNode>,
    },
    /// Two-input join pipeline breaker (`NonCooperative`, `Eager`).
    Join {
        /// Left input plan.
        left: Box<PhysicalNode>,
        /// Right input plan.
        right: Box<PhysicalNode>,
    },
    /// Cooperative cancellation wrapper inserted by [`EnsureCooperative`] (`Cooperative`, `Lazy`).
    Cooperative {
        /// Wrapped child plan.
        input: Box<PhysicalNode>,
    },
}

impl PhysicalNode {
    /// Declares this operator's scheduling and evaluation properties.
    #[must_use]
    pub const fn properties(&self) -> PlanProperties {
        match self {
            Self::Scan { .. } | Self::FilterProject { .. } => PlanProperties {
                scheduling: SchedulingType::NonCooperative,
                evaluation: EvaluationType::Lazy,
            },
            Self::TopK { .. } | Self::Sort { .. } | Self::Aggregate { .. } | Self::Join { .. } => {
                PlanProperties {
                    scheduling: SchedulingType::NonCooperative,
                    evaluation: EvaluationType::Eager,
                }
            }
            Self::Cooperative { .. } => PlanProperties {
                scheduling: SchedulingType::Cooperative,
                evaluation: EvaluationType::Lazy,
            },
        }
    }

    /// Returns `true` if this node has no children.
    #[must_use]
    pub const fn is_leaf(&self) -> bool {
        matches!(self, Self::Scan { .. })
    }
}

/// Physical optimizer pass that inserts [`PhysicalNode::Cooperative`] wrappers over every
/// non-cooperative leaf or eager boundary not already governed by an unbroken cooperative
/// ancestor.
#[derive(Clone, Copy, Debug, Default)]
pub struct EnsureCooperative;

impl EnsureCooperative {
    /// Creates a new [`EnsureCooperative`] pass.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Optimizes `plan` so every leaf and eager boundary executes cooperatively. Idempotent:
    /// applying [`Self::optimize`] repeatedly yields an identical tree with no double-wrapping.
    #[must_use]
    pub fn optimize(&self, plan: PhysicalNode) -> PhysicalNode {
        let mut ancestry = Vec::new();
        Self::transform(plan, &mut ancestry)
    }

    fn transform(
        plan: PhysicalNode,
        ancestry: &mut Vec<(SchedulingType, EvaluationType)>,
    ) -> PhysicalNode {
        let props = plan.properties();
        ancestry.push((props.scheduling, props.evaluation));

        let rebuilt = match plan {
            PhysicalNode::Scan { name } => PhysicalNode::Scan { name },
            PhysicalNode::FilterProject { input } => PhysicalNode::FilterProject {
                input: Box::new(Self::transform(*input, ancestry)),
            },
            PhysicalNode::TopK { input } => PhysicalNode::TopK {
                input: Box::new(Self::transform(*input, ancestry)),
            },
            PhysicalNode::Sort { input } => PhysicalNode::Sort {
                input: Box::new(Self::transform(*input, ancestry)),
            },
            PhysicalNode::Aggregate { input } => PhysicalNode::Aggregate {
                input: Box::new(Self::transform(*input, ancestry)),
            },
            PhysicalNode::Join { left, right } => PhysicalNode::Join {
                left: Box::new(Self::transform(*left, ancestry)),
                right: Box::new(Self::transform(*right, ancestry)),
            },
            PhysicalNode::Cooperative { input } => PhysicalNode::Cooperative {
                input: Box::new(Self::transform(*input, ancestry)),
            },
        };

        ancestry.pop();

        let is_cooperative = props.scheduling == SchedulingType::Cooperative;
        let is_leaf = rebuilt.is_leaf();
        let is_eager = props.evaluation == EvaluationType::Eager;

        let mut is_under_cooperative_context = false;
        for &(sched, eval) in ancestry.iter().rev() {
            if sched == SchedulingType::Cooperative {
                is_under_cooperative_context = true;
                break;
            } else if eval == EvaluationType::Eager {
                is_under_cooperative_context = false;
                break;
            }
        }

        if (is_leaf || is_eager) && !is_cooperative && !is_under_cooperative_context {
            PhysicalNode::Cooperative {
                input: Box::new(rebuilt),
            }
        } else {
            rebuilt
        }
    }
}

/// Cooperative input-batch wrapper enforcing [`ExecCtx::check_cancel`] on every pulled storage
/// batch by construction.
pub(crate) struct CooperativeInput<'r> {
    inner: Input<'r>,
    ctx: ExecCtx,
}

impl<'r> CooperativeInput<'r> {
    #[inline]
    pub(crate) fn new(inner: Input<'r>, ctx: ExecCtx) -> Self {
        Self { inner, ctx }
    }

    #[inline]
    pub(crate) fn is_stream(&self) -> bool {
        matches!(self.inner, Input::Stream(_))
    }

    /// Borrows the single buffered batch when the input is `Input::One(Some(_))`.
    #[inline]
    pub(crate) fn one_batch(&self) -> Option<&Batch> {
        match &self.inner {
            Input::One(Some(b)) => Some(b),
            _ => None,
        }
    }

    /// Pulls the next input batch, polling cooperative cancellation before pulling from storage.
    #[inline]
    pub(crate) fn next_batch(&mut self) -> Result<Option<Batch>> {
        self.ctx.check_cancel()?;
        match &mut self.inner {
            Input::One(slot) => Ok(slot.take()),
            Input::Stream(stream) => stream.next().transpose(),
        }
    }
}

/// Runtime cooperative wrapper around any pull-based [`Operator`], enforcing
/// [`ExecCtx::check_cancel`] and [`ExecCtx::check`] at every batch boundary even when the inner
/// operator does not poll cancellation itself.
pub(crate) struct CooperativeOp<O> {
    inner: O,
    ctx: ExecCtx,
}

impl<O> CooperativeOp<O> {
    #[inline]
    pub(crate) fn new(inner: O, ctx: ExecCtx) -> Self {
        Self { inner, ctx }
    }
}

impl<O: Operator> Operator for CooperativeOp<O> {
    #[inline]
    fn next_batch(&mut self) -> Result<Option<ResultBatch>> {
        self.ctx.check_cancel()?;
        let out = self.inner.next_batch()?;
        if out.is_some() {
            self.ctx.check()?;
        }
        Ok(out)
    }

    #[inline]
    fn moves(&self) -> Moves {
        self.inner.moves()
    }

    #[inline]
    fn batches_consumed(&self) -> usize {
        self.inner.batches_consumed()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use rizzdb_core::{Column, DataType, Error, Value};

    use super::*;
    use crate::budget::CancelToken;

    fn count_coop(node: &PhysicalNode) -> usize {
        match node {
            PhysicalNode::Scan { .. } => 0,
            PhysicalNode::FilterProject { input }
            | PhysicalNode::TopK { input }
            | PhysicalNode::Sort { input }
            | PhysicalNode::Aggregate { input } => count_coop(input),
            PhysicalNode::Join { left, right } => count_coop(left) + count_coop(right),
            PhysicalNode::Cooperative { input } => 1 + count_coop(input),
        }
    }

    #[test]
    fn ensure_cooperative_wraps_leaves_and_eager_boundaries_idempotently() {
        let pass = EnsureCooperative::new();

        // 1. Lazy pipeline: FilterProject(Scan) -> FilterProject(Cooperative(Scan))
        let lazy = PhysicalNode::FilterProject {
            input: Box::new(PhysicalNode::Scan { name: "tbl" }),
        };
        let opt1 = pass.optimize(lazy);
        assert_eq!(
            opt1,
            PhysicalNode::FilterProject {
                input: Box::new(PhysicalNode::Cooperative {
                    input: Box::new(PhysicalNode::Scan { name: "tbl" }),
                }),
            }
        );
        assert_eq!(count_coop(&opt1), 1);
        // Idempotency across 5 runs.
        let mut cur = opt1.clone();
        for _ in 0..5 {
            cur = pass.optimize(cur);
            assert_eq!(cur, opt1, "EnsureCooperative must be idempotent");
        }

        // 2. Eager pipeline: Sort(FilterProject(Scan)) wraps BOTH Scan and Sort because Sort is
        //    Eager and resets cooperative ancestry for its children.
        let eager = PhysicalNode::Sort {
            input: Box::new(PhysicalNode::FilterProject {
                input: Box::new(PhysicalNode::Scan { name: "tbl" }),
            }),
        };
        let opt_eager = pass.optimize(eager);
        assert_eq!(
            opt_eager,
            PhysicalNode::Cooperative {
                input: Box::new(PhysicalNode::Sort {
                    input: Box::new(PhysicalNode::FilterProject {
                        input: Box::new(PhysicalNode::Cooperative {
                            input: Box::new(PhysicalNode::Scan { name: "tbl" }),
                        }),
                    }),
                }),
            }
        );
        assert_eq!(count_coop(&opt_eager), 2);
        assert_eq!(pass.optimize(opt_eager.clone()), opt_eager);

        // 3. Join(Scan, Aggregate(Scan)) wraps Join, left Scan, Aggregate, and right Scan (4).
        let join = PhysicalNode::Join {
            left: Box::new(PhysicalNode::Scan { name: "l" }),
            right: Box::new(PhysicalNode::Aggregate {
                input: Box::new(PhysicalNode::Scan { name: "r" }),
            }),
        };
        let opt_join = pass.optimize(join);
        assert_eq!(count_coop(&opt_join), 4);
        assert_eq!(pass.optimize(opt_join.clone()), opt_join);
    }

    /// Deliberately non-cooperative operator that ignores cancellation and produces infinite batches.
    struct UncooperativeOp {
        emitted: usize,
        cancel_after: usize,
        flag: Arc<AtomicBool>,
    }

    impl Operator for UncooperativeOp {
        fn next_batch(&mut self) -> Result<Option<ResultBatch>> {
            self.emitted += 1;
            if self.emitted == self.cancel_after {
                self.flag.store(true, Ordering::Relaxed);
            }
            let mut col = Column::empty(DataType::Int64);
            col.push(&Value::Int64(self.emitted as i64));
            Ok(Some(ResultBatch::new(vec![col])))
        }

        fn moves(&self) -> Moves {
            Moves::default()
        }

        fn batches_consumed(&self) -> usize {
            self.emitted
        }
    }

    #[test]
    fn cooperative_op_cancels_non_cooperative_inner_operator() {
        let flag = Arc::new(AtomicBool::new(false));
        let (ctx, _guard) = ExecCtx::new(None, CancelToken::new(None, Some(Arc::clone(&flag))));
        let inner = UncooperativeOp {
            emitted: 0,
            cancel_after: 3,
            flag,
        };
        let mut coop = CooperativeOp::new(inner, ctx);
        assert!(coop.next_batch().unwrap().is_some());
        assert!(coop.next_batch().unwrap().is_some());
        // Batch 3 trips `flag` inside `inner`; `CooperativeOp` catches it immediately on post-batch
        // check or next pull and returns QueryCancelled without ever looping unboundedly.
        let res3 = coop.next_batch();
        let err = match res3 {
            Err(e) => e,
            Ok(_) => coop.next_batch().unwrap_err(),
        };
        assert!(
            matches!(err, Error::QueryCancelled { .. }),
            "expected QueryCancelled, got {err:?}"
        );
    }
}
