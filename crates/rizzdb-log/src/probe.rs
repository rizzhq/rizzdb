//! Test instrumentation: which protocol step the durable layer is in. The probe itself is
//! compiled only with the `testing` feature (Phase 29a); the durable layer's call sites go
//! through `#[inline]` helpers that are empty without it.

#[cfg(feature = "testing")]
use std::sync::{Arc, Mutex};

/// A protocol step, recorded when the step starts and kept until the next step starts, so a test
/// that checks for a halt after each call can tell which step the halt interrupted.
#[cfg(feature = "testing")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Phase {
    /// No operation in progress.
    #[default]
    Idle,
    /// `Durable::create`.
    Create,
    /// Appending and syncing a frame to the current segment.
    Append,
    /// Creating a new segment.
    Rollover,
    /// Checkpoint step 1: writing the component files.
    CheckpointWrite,
    /// Checkpoint step 2: writing the manifest.
    ManifestWrite,
    /// Checkpoint step 3: deleting obsolete files.
    CheckpointCleanup,
    /// Recovery steps 1–3: reading manifest, checkpoint and WAL.
    RecoveryRead,
    /// Recovery step 4: re-persisting.
    RecoveryRepersist,
    /// Recovery step 5: cleanup.
    RecoveryCleanup,
    /// Phase 25a (item A1): the runtime orphan scan at the first install after a recovery
    /// that wrote no manifest.
    RuntimeOrphanScan,
}

/// Shared cell updated by the durable layer; `None` in production.
#[cfg(feature = "testing")]
#[derive(Clone, Debug, Default)]
pub struct PhaseProbe(Arc<Mutex<Phase>>);

#[cfg(feature = "testing")]
impl PhaseProbe {
    /// The last recorded phase.
    pub fn get(&self) -> Phase {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Records a phase.
    pub fn set(&self, phase: Phase) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = phase;
    }
}

/// Records `phase` if a probe is configured.
#[cfg(feature = "testing")]
pub(crate) fn mark(probe: Option<&PhaseProbe>, phase: Phase) {
    if let Some(p) = probe {
        p.set(phase);
    }
}
