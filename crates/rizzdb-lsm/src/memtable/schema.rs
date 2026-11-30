//! The schema of one generation of the delta log (Phase 25b: what remains of the projection
//! segment, ADR 0035 decision 3).

use rizzdb_core::DataType;

/// The column types the entries of one generation of the delta log hold: what a memtable
/// generation's [`crate::memtable::DeltaWriter`] is built over (the column types of its table's
/// definition). Text and JSON values live in the generation's arenas, so a schema holds no
/// dictionary and no rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemSchema {
    types: Box<[DataType]>,
}

impl MemSchema {
    /// A schema of these column types, in slot order.
    pub fn new(types: &[DataType]) -> Self {
        Self {
            types: types.into(),
        }
    }

    /// The column types, in slot order.
    pub fn types(&self) -> &[DataType] {
        &self.types
    }
}
