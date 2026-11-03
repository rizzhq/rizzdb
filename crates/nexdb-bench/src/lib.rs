//! Phase 7 experiment harness (Phase 7 spec): Zipf data generator, loader, workload driver, shadow
//! oracle and measurements.
//!
//! The harness spawns threads (ADR 0011 amendment, Phase 7 spec) and measures with
//! `Instant::now` (Phase 10 spec, "Clock seam"); it is not engine code.

#![allow(clippy::disallowed_methods)]

pub mod crash;
pub mod data;
pub mod disk;
pub mod experiments;
pub mod ltm;
pub mod shadow;
pub mod workload;
