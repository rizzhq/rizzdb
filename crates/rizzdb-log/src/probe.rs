//! Test instrumentation: which protocol step the durable layer is in. The probe itself is
//! compiled only with the `testing` feature; the durable layer's call sites go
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
    /// The runtime orphan scan at the first install after a recovery that wrote no manifest.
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

#[cfg(feature = "testing")]
static PROBE_COUNTS: std::sync::OnceLock<Mutex<std::collections::BTreeMap<&'static str, u64>>> =
    std::sync::OnceLock::new();

#[cfg(feature = "testing")]
static BUGGIFY_ARMED: std::sync::OnceLock<Mutex<std::collections::BTreeMap<&'static str, u32>>> =
    std::sync::OnceLock::new();

/// Records that an instrumented rare/recovery/fault branch was reached during testing
/// for coverage-probe assertions. Compiles to a zero-cost no-op without `testing`.
#[inline]
pub fn code_probe(_name: &'static str) {
    #[cfg(feature = "testing")]
    {
        let map = PROBE_COUNTS.get_or_init(|| Mutex::new(std::collections::BTreeMap::new()));
        let mut g = map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *g.entry(_name).or_insert(0) += 1;
    }
}

/// Returns `true` when test code has deterministically armed fault/edge-case injection for `name`
/// for deterministic fault-injection sweeps. Compiles to constant `false` without `testing`.
#[inline]
pub fn buggify(_name: &'static str) -> bool {
    #[cfg(feature = "testing")]
    {
        let Some(map) = BUGGIFY_ARMED.get() else {
            return false;
        };
        let mut g = map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(rem) = g.get_mut(_name)
            && *rem > 0
        {
            *rem -= 1;
            return true;
        }
        false
    }
    #[cfg(not(feature = "testing"))]
    {
        false
    }
}

/// Returns the number of times [`code_probe`] fired for `name` in this test process.
#[cfg(feature = "testing")]
pub fn probe_hits(name: &str) -> u64 {
    PROBE_COUNTS
        .get()
        .map(|m| {
            m.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(name)
                .copied()
                .unwrap_or(0)
        })
        .unwrap_or(0)
}

/// Clears all recorded [`code_probe`] counts in this test process.
#[cfg(feature = "testing")]
pub fn reset_probes() {
    if let Some(m) = PROBE_COUNTS.get() {
        m.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

/// Arms [`buggify`] to return `true` the next `count` times `name` is evaluated.
#[cfg(feature = "testing")]
pub fn arm_buggify(name: &'static str, count: u32) {
    let map = BUGGIFY_ARMED.get_or_init(|| Mutex::new(std::collections::BTreeMap::new()));
    let mut g = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if count == 0 {
        g.remove(name);
    } else {
        g.insert(name, count);
    }
}

/// Disarms all [`buggify`] points in this test process.
#[cfg(feature = "testing")]
pub fn clear_buggify() {
    if let Some(m) = BUGGIFY_ARMED.get() {
        m.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}
