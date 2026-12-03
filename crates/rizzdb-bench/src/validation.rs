//! Phase 29a (criterion 5, spec "Benchmarks and harnesses"): the shadow validator (ADR-0017
//! amendment 8) of the measurement subcommands. With the `verify` feature it is
//! `rizzdb_txn::testing::ShadowValidator`; without it nothing is attached and nothing is
//! checked, so such a run measures a lighter commit path than P2's runs did (the validator
//! subscribes inside the commit section) and says so ([`VALIDATION`]).

use rizzdb_txn::EngineInner;

/// The validation line every subcommand with a shadow validator prints.
pub const VALIDATION: &str = if cfg!(feature = "verify") {
    "validation: shadow validator (verify feature)"
} else {
    "validation: skipped (no verify feature)"
};

/// The shadow validator of a run, or nothing without the `verify` feature.
#[derive(Debug)]
pub struct Validator {
    #[cfg(feature = "verify")]
    inner: rizzdb_txn::testing::ShadowValidator,
}

impl Validator {
    /// Attaches the shadow validator to `engine` (with `verify`; else nothing).
    ///
    /// # Panics
    ///
    /// If the validator cannot attach.
    #[cfg_attr(not(feature = "verify"), allow(unused_variables))]
    pub fn attach(engine: &EngineInner) -> Self {
        Self {
            #[cfg(feature = "verify")]
            inner: rizzdb_txn::testing::ShadowValidator::attach(engine).expect("shadow validator"),
        }
    }

    /// Checks the records committed since the last drain (with `verify`; else nothing).
    ///
    /// # Panics
    ///
    /// On a record that breaks a row-level rule (the validator's check).
    pub fn drain(&mut self) {
        #[cfg(feature = "verify")]
        self.inner.drain();
    }
}
