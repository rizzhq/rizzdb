//! Primary-key ranges (Phase 3 spec, "Key ranges"; Phase 22: ranges of encoded keys, ADR 0025
//! decision 4).

use std::ops::Bound;

use crate::error::{Error, Result};
use crate::key::{Key, key_column_error};
use crate::schema::TableDef;
use crate::types::DataType;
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
        let pk = def.key_column();
        let pk_type = def.columns[pk.index()].data_type;
        for bound in [&self.lower, &self.upper] {
            if let Bound::Included(v) | Bound::Excluded(v) = bound
                && !pk_type.admits(v)
            {
                return Err(Error::TypeMismatch { column: pk });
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

/// A range of encoded keys (ADR 0025 decision 4). A non-empty range's bounds are valid
/// `BTreeMap::range` bounds.
///
/// Phase 22 item 6: beside [`KeyRange`] under this temporary name, not yet used by the engine;
/// item 7d deletes today's `KeyRange` and renames this type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedKeyRange {
    /// Lower bound.
    pub lower: Bound<Key>,
    /// Upper bound.
    pub upper: Bound<Key>,
}

impl EncodedKeyRange {
    /// The range of all keys.
    pub fn all() -> Self {
        Self {
            lower: Bound::Unbounded,
            upper: Bound::Unbounded,
        }
    }

    /// The empty range, `(Excluded(k), Excluded(k))`.
    fn empty(k: Key) -> Self {
        Self {
            lower: Bound::Excluded(k.clone()),
            upper: Bound::Excluded(k),
        }
    }

    /// The range of keys over the key columns' `types` between bounds on value prefixes of
    /// length `1..=types.len()`. A bound on a prefix `p` bounds every key extending `p`:
    /// `Included(p)` lower → `Included(enc(p))`; `Excluded(p)` lower → `Included(succ(enc(p)))`,
    /// and the empty range if `enc(p)` is all `0xFF` (no key is above every extension of `p`);
    /// `Included(p)` upper → `Excluded(succ(enc(p)))`, and `Unbounded` if `enc(p)` is all
    /// `0xFF`; `Excluded(p)` upper → `Excluded(enc(p))`. A full-length bound is the ordinary
    /// bound on that key (its extensions are itself). The empty range is
    /// `(Excluded(k), Excluded(k))` for some key `k`, reported by [`Self::is_empty`].
    ///
    /// # Errors
    ///
    /// As [`Key::encode_typed`] for each bound's prefix (with `types` cut to its length), and
    /// `ArityMismatch` for an empty prefix or one longer than `types`.
    pub fn from_typed_values(
        types: &[DataType],
        lower: Bound<&[Value]>,
        upper: Bound<&[Value]>,
    ) -> Result<Self> {
        let encode = |p: &[Value]| -> Result<(Key, bool)> {
            if p.is_empty() || p.len() > types.len() {
                return Err(Error::ArityMismatch {
                    expected: types.len(),
                    actual: p.len(),
                });
            }
            Ok((
                Key::encode_typed(&types[..p.len()], p)?,
                p.len() < types.len(),
            ))
        };
        let lower = match lower {
            Bound::Unbounded => Bound::Unbounded,
            Bound::Included(p) => Bound::Included(encode(p)?.0),
            Bound::Excluded(p) => match encode(p)? {
                (k, false) => Bound::Excluded(k),
                (k, true) => match k.succ() {
                    Some(s) => Bound::Included(s),
                    None => {
                        // Still check the upper bound's values.
                        if let Bound::Included(u) | Bound::Excluded(u) = upper {
                            encode(u)?;
                        }
                        return Ok(Self::empty(k));
                    }
                },
            },
        };
        let upper = match upper {
            Bound::Unbounded => Bound::Unbounded,
            Bound::Excluded(p) => Bound::Excluded(encode(p)?.0),
            Bound::Included(p) => match encode(p)? {
                (k, false) => Bound::Included(k),
                (k, true) => k.succ().map_or(Bound::Unbounded, Bound::Excluded),
            },
        };
        Ok(Self { lower, upper })
    }

    /// The range of keys of `def` between bounds on value prefixes of its key
    /// ([`Self::from_typed_values`] with `def`'s key types; errors name the key column).
    ///
    /// # Errors
    ///
    /// As [`Key::encode`] for each bound's prefix, and `ArityMismatch` for an empty prefix or
    /// one longer than the key.
    pub fn from_values(
        def: &TableDef,
        lower: Bound<&[Value]>,
        upper: Bound<&[Value]>,
    ) -> Result<Self> {
        Self::from_typed_values(&def.key_types(), lower, upper)
            .map_err(|e| key_column_error(def, e))
    }

    /// All keys of `def` starting with the values `prefix` ([`Self::prefix_typed`]).
    ///
    /// # Errors
    ///
    /// As [`Self::from_values`].
    pub fn prefix(def: &TableDef, prefix: &[Value]) -> Result<Self> {
        Self::prefix_typed(&def.key_types(), prefix).map_err(|e| key_column_error(def, e))
    }

    /// All keys over the key columns' `types` starting with the values `prefix` (length
    /// `1..=types.len()`; the full length is the one key).
    ///
    /// # Errors
    ///
    /// As [`Self::from_typed_values`].
    pub fn prefix_typed(types: &[DataType], prefix: &[Value]) -> Result<Self> {
        Self::from_typed_values(types, Bound::Included(prefix), Bound::Included(prefix))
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
    pub fn contains(&self, key: &Key) -> bool {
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
    pub fn bounds(&self) -> (Bound<&Key>, Bound<&Key>) {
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

    mod encoded {
        use std::collections::BTreeSet;

        use proptest::prelude::*;

        use super::*;
        use crate::key::tests::{key_type, key_value};

        /// Key types of arity 1–3, a set of keys over them, and two bound tuples (each a key of
        /// the set or a fresh one), with a kind (0 unbounded, 1 included, 2 excluded) and a
        /// prefix length per bound.
        #[allow(clippy::type_complexity)]
        fn case()
        -> impl Strategy<Value = (Vec<DataType>, Vec<Vec<Value>>, [(u8, usize, Vec<Value>); 2])>
        {
            prop::collection::vec(key_type(), 1..=3).prop_flat_map(|types| {
                let tuple = types.iter().map(|t| key_value(*t)).collect::<Vec<_>>();
                let n = types.len();
                let bound = (0u8..3, 1..=n, tuple.clone(), any::<prop::sample::Index>());
                (
                    Just(types),
                    prop::collection::vec(tuple, 1..24),
                    bound.clone(),
                    bound,
                )
                    .prop_map(|(types, keys, b0, b1)| {
                        let pick = |(kind, len, fresh, i): (
                            u8,
                            usize,
                            Vec<Value>,
                            prop::sample::Index,
                        )| {
                            // Half of the bounds come from the set's keys (shared prefixes).
                            let from = if kind % 2 == 0 && i.index(4) < 3 {
                                keys[i.index(keys.len())].clone()
                            } else {
                                fresh
                            };
                            (kind, len, from[..len].to_vec())
                        };
                        let bounds = [pick(b0), pick(b1)];
                        (types, keys, bounds)
                    })
            })
        }

        fn bound(kind: u8, p: &[Value]) -> Bound<&[Value]> {
            match kind {
                0 => Unbounded,
                1 => Included(p),
                _ => Excluded(p),
            }
        }

        /// The prefix semantics on value tuples (`Vec<Value>` order, not `Key`).
        fn in_range(t: &[Value], lower: Bound<&[Value]>, upper: Bound<&[Value]>) -> bool {
            let above = match lower {
                Unbounded => true,
                Included(p) => t[..p.len()] >= *p,
                Excluded(p) => t[..p.len()] > *p,
            };
            let below = match upper {
                Unbounded => true,
                Included(p) => t[..p.len()] <= *p,
                Excluded(p) => t[..p.len()] < *p,
            };
            above && below
        }

        proptest! {
            #![proptest_config(ProptestConfig { cases: 1024, ..nexdb_model::seed::proptest_config() })]

            /// Every bound kind × prefix length against a brute-force filter over the tuples,
            /// through `contains` and through `BTreeSet::range` on a non-empty range.
            #[test]
            fn ranges_equal_the_prefix_filter((types, keys, [(lk, _, lp), (uk, _, up)]) in case()) {
                let (lower, upper) = (bound(lk, &lp), bound(uk, &up));
                let range = EncodedKeyRange::from_typed_values(&types, lower, upper).unwrap();
                let set: BTreeSet<Key> = keys
                    .iter()
                    .map(|t| Key::encode_typed(&types, t).unwrap())
                    .collect();
                let expected: BTreeSet<Key> = keys
                    .iter()
                    .filter(|t| in_range(t, lower, upper))
                    .map(|t| Key::encode_typed(&types, t).unwrap())
                    .collect();
                let by_contains: BTreeSet<Key> =
                    set.iter().filter(|k| range.contains(k)).cloned().collect();
                prop_assert_eq!(&by_contains, &expected, "{:?}", range);
                if range.is_empty() {
                    prop_assert!(expected.is_empty());
                } else {
                    let by_range: BTreeSet<Key> = set.range(range.bounds()).cloned().collect();
                    prop_assert_eq!(&by_range, &expected);
                }
                // A prefix range holds exactly the keys extending the prefix.
                let prefix = EncodedKeyRange::prefix_typed(&types, &lp).unwrap();
                for (t, k) in keys.iter().zip(keys.iter().map(|t| Key::encode_typed(&types, t).unwrap())) {
                    prop_assert_eq!(prefix.contains(&k), t.starts_with(&lp));
                }
            }
        }

        fn int(v: i64) -> Value {
            Value::Int64(v)
        }

        /// The all-`0xFF` prefix (an `Int64` of `i64::MAX`, eight `0xFF`): as an excluded lower
        /// bound the range is empty, as an included upper bound it is unbounded; as a full-length
        /// key both are ordinary bounds.
        #[test]
        fn all_ff_prefixes() {
            let two = [DataType::Int64, DataType::Int64];
            let max = [int(i64::MAX)];
            let r = EncodedKeyRange::from_typed_values(&two, Excluded(&max), Unbounded).unwrap();
            assert!(r.is_empty());
            let k = |a: i64, b: i64| Key::encode_typed(&two, &[int(a), int(b)]).unwrap();
            assert!(!r.contains(&k(i64::MAX, i64::MAX)));
            let r = EncodedKeyRange::from_typed_values(&two, Unbounded, Included(&max)).unwrap();
            assert_eq!(r.upper, Unbounded);
            assert!(r.contains(&k(i64::MAX, i64::MAX)));
            let r = EncodedKeyRange::prefix_typed(&two, &max).unwrap();
            assert_eq!(r.upper, Unbounded);
            assert!(r.contains(&k(i64::MAX, 0)) && !r.contains(&k(i64::MAX - 1, i64::MAX)));
            // The empty range with an upper bound still checks the upper bound's values.
            assert!(matches!(
                EncodedKeyRange::from_typed_values(&two, Excluded(&max), Included(&[Value::Null])),
                Err(Error::NullViolation { .. })
            ));
            // Full length: ordinary bounds.
            let one = [DataType::Int64];
            let r = EncodedKeyRange::from_typed_values(&one, Excluded(&max), Unbounded).unwrap();
            assert!(!r.is_empty() && !r.contains(&k(0, 0)));
            assert_eq!(r.lower, Excluded(Key::encode_typed(&one, &max).unwrap()));
            let r = EncodedKeyRange::from_typed_values(&one, Unbounded, Included(&max)).unwrap();
            assert_eq!(r.upper, Included(Key::encode_typed(&one, &max).unwrap()));
        }

        #[test]
        fn emptiness_and_errors() {
            let t = [DataType::Int64, DataType::Text];
            let r = |l: Bound<&[Value]>, u: Bound<&[Value]>| {
                EncodedKeyRange::from_typed_values(&t, l, u).unwrap()
            };
            let five = [int(5)];
            assert!(!r(Included(&five), Included(&five)).is_empty());
            assert!(r(Included(&five), Excluded(&five)).is_empty());
            assert!(r(Excluded(&five), Included(&five)).is_empty());
            assert!(r(Excluded(&five), Excluded(&five)).is_empty());
            assert!(r(Included(&[int(7)]), Included(&five)).is_empty());
            assert!(!EncodedKeyRange::all().is_empty());
            assert!(EncodedKeyRange::all().contains(&Key::from_bytes(&[])));
            for bad in [&[][..], &[int(1), Value::text("a"), int(2)][..]] {
                assert!(matches!(
                    EncodedKeyRange::from_typed_values(&t, Included(bad), Unbounded),
                    Err(Error::ArityMismatch { expected: 2, .. })
                ));
                assert!(matches!(
                    EncodedKeyRange::prefix_typed(&t, bad),
                    Err(Error::ArityMismatch { expected: 2, .. })
                ));
            }
            assert!(matches!(
                EncodedKeyRange::from_typed_values(&t, Unbounded, Excluded(&[Value::text("a")])),
                Err(Error::TypeMismatch { .. })
            ));
        }
    }
}
