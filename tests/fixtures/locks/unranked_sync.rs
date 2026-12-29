//! Fixture for `unranked_sync_locks` (`ADR-0019`).
//! Lines marked with the violation tag must be flagged; unmarked lines must stay clean.

use rizzdb_sync::locks::{RankedEngineMutex, RankedMutex, RankedRwLock, rank};
use rizzdb_sync::sync::{EngineMutex, engine_lock as raw_engine_lock, lock, read};

struct BadHolder {
    raw: EngineMutex<u32>, // VIOLATION: raw EngineMutex field
    qualified: rizzdb_sync::sync::EngineMutex<u32>, // VIOLATION: qualified EngineMutex field
}

struct GoodHolder {
    ranked_m: RankedMutex<u32, { rank::LEAF }>,
    ranked_e: RankedEngineMutex<u32, { rank::LEAF }>,
    ranked_rw: RankedRwLock<u32, { rank::LEAF }>,
}

fn bad_calls(m: &Mutex<u32>, em: &EngineMutex<u32>, rw: &RwLock<u32>) { // VIOLATION: raw EngineMutex param
    let _ = lock(m); // VIOLATION: imported sync::lock
    let _ = raw_engine_lock(em); // VIOLATION: renamed sync::engine_lock
    let _ = read(rw); // VIOLATION: imported sync::read
    let _ = rizzdb_sync::sync::write(rw); // VIOLATION: qualified sync::write
    let _ = rizzdb_sync::sync::lock(m); // VIOLATION: qualified sync::lock
    let _ = rizzdb_sync::sync::engine_lock(em); // VIOLATION: qualified sync::engine_lock
    let _ = EngineMutex::new(1u32); // VIOLATION: raw EngineMutex ctor
}

fn good_calls(h: &GoodHolder) {
    let _ = h.ranked_m.lock();
    let _ = h.ranked_e.lock();
    let _ = h.ranked_rw.read();
    let _ = h.ranked_rw.write();
}

#[cfg(test)]
fn allowed_in_tests(m: &Mutex<u32>, em: &EngineMutex<u32>) {
    let _ = lock(m);
    let _ = rizzdb_sync::sync::engine_lock(em);
}

#[cfg(feature = "testing")]
fn allowed_in_testing(m: &Mutex<u32>) {
    let _ = rizzdb_sync::sync::lock(m);
}
