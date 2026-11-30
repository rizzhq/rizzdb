// Fixture of `cargo xtask check-disallowed` (Phase 28, "Check commands"): a loom file (its name
// ends in `_loom.rs`), whose declaring `mod` carries the cfg(loom) gate, so `loom_` names are
// allowed anywhere in it. This file is never compiled.

fn loom_model_in_this_file() {} // allowed: a loom file
mod loom_any_name {} // allowed: a loom file
fn bloom_still_flagged() {} // VIOLATION: `bloom_` matches the filter, also in a loom file
