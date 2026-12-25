// Fixture for `memory_method_bans`: every marked line must be flagged and no others.

fn bad_calls(mgr: &MemoryManager, guard: &mut MemoryGuard) {
    let _ = MemoryManager::unlimited(); // VIOLATION: unlimited banned in prod
    let _ = MemoryManager::new(1024); // VIOLATION: standalone MemoryManager::new banned in prod
    let _ = QueryMemoryPool::new(1024); // VIOLATION: standalone pool banned in prod
    let _ = mgr.reserve_mandatory(MemoryClass::Cache, 64); // VIOLATION: unmarked reserve_mandatory
    guard.grow_mandatory(64); // VIOLATION: unmarked grow_mandatory
    guard.resize_mandatory(128); // VIOLATION: unmarked resize_mandatory
}

fn ok_calls(mgr: &MemoryManager, guard: &mut MemoryGuard) {
    // mem-mandatory: startup WAL replay
    let _ = mgr.reserve_mandatory(MemoryClass::MaintenanceRecovery, 64);
    // mem-mandatory: post-materialize accounting delta
    guard.grow_mandatory(64);
    guard.resize_mandatory(128); // mem-mandatory: inline justification
}

#[cfg(test)]
mod tests {
    fn test_allowed(mgr: &MemoryManager, guard: &mut MemoryGuard) {
        let _ = MemoryManager::unlimited();
        let _ = MemoryManager::new(1024);
        let _ = QueryMemoryPool::new(1024);
        let _ = mgr.reserve_mandatory(MemoryClass::Cache, 64);
        guard.grow_mandatory(64);
        guard.resize_mandatory(128);
    }
}

#[cfg(feature = "testing")]
fn testing_allowed() {
    let _ = MemoryManager::unlimited();
    let _ = MemoryManager::new(1024);
    let _ = QueryMemoryPool::new(1024);
}
