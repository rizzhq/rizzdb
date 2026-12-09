//! Fixture of `cargo xtask check-disallowed` (ADR-0019): raw `std::sync::{Mutex, RwLock}`
//! constructors (and any `std::sync::RwLock` type) in engine production code must either use
//! `rizzdb_base::sync` or carry an explicit `// lock: <rank or leaf justification>` marker.
//! The rule must report exactly the lines ending with a VIOLATION comment.

use std::sync::{Arc, Mutex, RwLock};

pub struct Bad {
    pub raw_rw: std::sync::RwLock<()>, // VIOLATION: raw std::sync::RwLock field
    // lock: leaf (justified field)
    pub ok_rw: std::sync::RwLock<()>,
    pub imported_rw: RwLock<u32>, // VIOLATION: imported std::sync::RwLock type
    pub ok_mutex_field: std::sync::Mutex<u32>,
}

pub fn constructors() {
    let _a = std::sync::Mutex::new(1); // VIOLATION: unmarked std::sync::Mutex::new
    let _b = std::sync::Mutex::<u32>::default(); // VIOLATION: unmarked std::sync::Mutex::default
    let _c = Mutex::new(2); // VIOLATION: unmarked imported Mutex::new
    let _d = Mutex::<u32>::default(); // VIOLATION: unmarked imported Mutex::default
    let _e = RwLock::new(3); // VIOLATION: unmarked imported RwLock::new
    // lock: rank::LEAF
    let _ok1 = std::sync::Mutex::new(1);
    let _ok2 = Mutex::new(2); // lock: leaf (local scratch)
    // A `rizzdb_base::sync` constructor is loom-aware and allowed without a marker.
    let _loom_ok = rizzdb_base::sync::Mutex::new(4);
    let _loom_rw_ok = rizzdb_base::sync::RwLock::new(5);
    let _arc = Arc::new(0);
}

#[cfg(feature = "testing")]
pub fn testing_hook() {
    let _hook = std::sync::Mutex::new(None::<u32>);
    let _rw = std::sync::RwLock::new(());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_test_locks_allowed() {
        let _m = Mutex::new(1);
        let _r = std::sync::RwLock::new(2);
    }
}
