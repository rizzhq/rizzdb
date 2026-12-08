//! **Test support**: the ordered-index read probe, behind the `testing` feature.

#[cfg(feature = "testing")]
impl crate::EngineInner {
    /// **Test only**: sets a probe that the next ordered-index read runs
    /// once, between its entry read and its row fetch, with no engine lock held (the probe may
    /// run GC and the storage task's steps, standing in for them running concurrently).
    #[doc(hidden)]
    pub fn set_index_read_probe(&self, probe: Option<crate::CheckpointHook>) {
        *self
            .hooks
            .index_read_probe
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = probe;
    }

    /// Takes and runs the index-read probe, if set.
    pub(super) fn run_index_read_probe(&self) {
        let probe = self
            .hooks
            .index_read_probe
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(probe) = probe {
            probe(self);
        }
    }
}
