//! Test and bench support (Phase 10 spec, "Checkpoints from a pinned snapshot", review
//! finding 1). Not used by the engine itself.

use nexdb_core::Result;
use nexdb_log::DurableState;

use crate::registry::MaintenancePurpose;
use crate::stream::Subscription;
use crate::{EngineInner, EngineSource};

/// The shadow validator (ADR 0017 amendment 8): a full [`DurableState`] fed from a
/// commit-stream subscription, which checks every committed record with
/// [`DurableState::validate_and_apply`], row-level rules included. The engine's durable layer
/// checks only the meta rules before the WAL append; this catches an engine bug that would make
/// the next recovery fail, at the commit that introduces it.
///
/// The subscription has unbounded capacity (it never disconnects). Harnesses call
/// [`ShadowValidator::drain`] periodically; dropping the validator drains it once more.
#[derive(Debug)]
pub struct ShadowValidator {
    state: DurableState,
    subscription: std::sync::Arc<Subscription>,
    records: u64,
}

impl ShadowValidator {
    /// Attaches to `engine` at its current state (after `create`, or after recovery: the
    /// authorities then hold exactly the recovered state). Takes the commit section briefly
    /// for the header and the subscription, then reads the rows from a maintenance pin.
    ///
    /// # Errors
    ///
    /// `Poisoned` if the engine is poisoned.
    pub fn attach(engine: &EngineInner) -> Result<Self> {
        let (header, pin, subscription) = engine.capture_header(MaintenancePurpose::Build, true)?;
        let subscription = subscription.expect("subscribed");
        let mut source = EngineSource {
            engine,
            ts: pin.ts(),
            hook: None,
        };
        let state = DurableState::from_source(&header, &mut source)?;
        drop(pin);
        Ok(Self {
            state,
            subscription,
            records: 0,
        })
    }

    /// Validates and applies every record published since the last call; returns how many.
    ///
    /// # Panics
    ///
    /// On the first record that violates a rule, naming the record and the rule.
    pub fn drain(&mut self) -> usize {
        assert!(
            !self.subscription.disconnected(),
            "shadow validator: subscription disconnected"
        );
        let mut n = 0;
        loop {
            let batch = self.subscription.take(1_024);
            if batch.is_empty() {
                return n;
            }
            for record in batch {
                if let Err(reason) = self.state.validate_and_apply(&record) {
                    panic!(
                        "shadow validator: {} violates a record rule: {reason}",
                        record.describe()
                    );
                }
                n += 1;
                self.records += 1;
            }
        }
    }

    /// The validated state (at the last drained record).
    pub fn state(&self) -> &DurableState {
        &self.state
    }

    /// Records validated so far.
    pub fn records(&self) -> u64 {
        self.records
    }
}

impl Drop for ShadowValidator {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.drain();
        }
        self.subscription.cancel();
    }
}
