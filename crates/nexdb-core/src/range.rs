//! Primary-key ranges (Phase 3 spec, "Key ranges").

use std::ops::Bound;

use crate::error::{Error, Result};
use crate::schema::TableDef;
use crate::value::Value;

/// A range of primary-key values; either side may be unbounded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyRange {
    /// Lower bound.
    pub lower: Bound<Value>,
    /// Upper bound.
    pub upper: Bound<Value>,
}

impl KeyRange {
    /// The range of all keys.
    pub fn all() -> Self {
        Self {
            lower: Bound::Unbounded,
            upper: Bound::Unbounded,
        }
    }

    /// Checks that each bounded side has the primary key's type (`Null` never does).
    pub fn validate(&self, def: &TableDef) -> Result<()> {
        let pk_type = def.columns[def.primary_key.index()].data_type;
        for bound in [&self.lower, &self.upper] {
            if let Bound::Included(v) | Bound::Excluded(v) = bound
                && v.data_type() != Some(pk_type)
            {
                return Err(Error::TypeMismatch {
                    column: def.primary_key,
                });
            }
        }
        Ok(())
    }

    /// Whether no key can be in the range: lower above upper, or equal bounds with an excluded
    /// side. Checked before any `BTreeMap::range` call, which panics on such bounds.
    pub fn is_empty(&self) -> bool {
        match (&self.lower, &self.upper) {
            (Bound::Unbounded, _) | (_, Bound::Unbounded) => false,
            (Bound::Included(l), Bound::Included(u)) => l > u,
            (Bound::Included(l) | Bound::Excluded(l), Bound::Included(u) | Bound::Excluded(u)) => {
                l >= u
            }
        }
    }

    /// Whether `key` is in the range.
    pub fn contains(&self, key: &Value) -> bool {
        let above = match &self.lower {
            Bound::Unbounded => true,
            Bound::Included(l) => key >= l,
            Bound::Excluded(l) => key > l,
        };
        let below = match &self.upper {
            Bound::Unbounded => true,
            Bound::Included(u) => key <= u,
            Bound::Excluded(u) => key < u,
        };
        above && below
    }

    /// The bounds as a `BTreeMap::range` argument. Only valid for a non-empty range.
    pub fn bounds(&self) -> (Bound<&Value>, Bound<&Value>) {
        (self.lower.as_ref(), self.upper.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Bound::{Excluded, Included, Unbounded};

    fn r(lower: Bound<i64>, upper: Bound<i64>) -> KeyRange {
        KeyRange {
            lower: lower.map(Value::Int64),
            upper: upper.map(Value::Int64),
        }
    }

    #[test]
    fn emptiness_covers_all_equal_bound_cases() {
        assert!(!r(Included(5), Included(5)).is_empty());
        assert!(r(Included(5), Excluded(5)).is_empty());
        assert!(r(Excluded(5), Included(5)).is_empty());
        assert!(r(Excluded(5), Excluded(5)).is_empty());
        assert!(r(Included(7), Included(3)).is_empty());
        assert!(r(Included(7), Excluded(3)).is_empty());
        assert!(!r(Unbounded, Excluded(i64::MIN)).is_empty());
        assert!(!r(Excluded(3), Unbounded).is_empty());
        assert!(!KeyRange::all().is_empty());
    }

    #[test]
    fn contains_respects_bound_kinds() {
        let range = r(Excluded(2), Included(4));
        assert_eq!(
            (1..=5)
                .filter(|k| range.contains(&Value::Int64(*k)))
                .collect::<Vec<_>>(),
            vec![3, 4]
        );
        assert!(KeyRange::all().contains(&Value::Int64(i64::MIN)));
    }
}
