//! Primary-key ranges (ranges of encoded keys, docs/internals/storage-and-wal.md) and ordered-index ranges
//! (ADR-0029: [`KeyRange::index`]).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use core::ops::Bound;

use crate::error::{Error, Result};
use crate::key::{IndexColumn, Key, key_column_error};
use crate::schema::TableDef;
use crate::types::DataType;
use crate::value::Value;

/// A range of encoded keys (docs/internals/storage-and-wal.md), built from bounds on value prefixes of a
/// table's key ([`KeyRange::from_values`], [`KeyRange::prefix`]). A non-empty range's bounds
/// are valid `BTreeMap::range` bounds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyRange {
    /// Lower bound.
    pub lower: Bound<Key>,
    /// Upper bound.
    pub upper: Bound<Key>,
}

impl KeyRange {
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

    /// The range of ordered-index entries over `cols` whose first `eq.len()` components equal
    /// `eq` and whose next component is within `lower`..`upper` ([`IndexKeyRange`]). A range bound
    /// never matches NULL: an `Unbounded` lower side on a nullable column starts above its NULLs.
    /// With `eq` covering every column the bounds must be `Unbounded`, and the range is every
    /// entry of that tuple.
    ///
    /// # Errors
    ///
    /// `ArityMismatch` if `eq` is longer than `cols`, or covers every column with a bound;
    /// `NullViolation` (naming the component's position) for NULL in `eq` or in a bound;
    /// `TypeMismatch` as [`Key::encode_index`].
    pub fn index(
        cols: &[IndexColumn],
        eq: &[Value],
        lower: Bound<&Value>,
        upper: Bound<&Value>,
    ) -> Result<Self> {
        let m = eq.len();
        let bounded = !matches!(lower, Bound::Unbounded) || !matches!(upper, Bound::Unbounded);
        if m > cols.len() || (m == cols.len() && bounded) {
            return Err(Error::ArityMismatch {
                expected: cols.len(),
                actual: m + usize::from(bounded),
            });
        }
        let null_at = |i: usize| Error::NullViolation {
            column: crate::ids::ColumnId::new(u16::try_from(i).unwrap_or(u16::MAX)),
        };
        if let Some(i) = eq.iter().position(|v| matches!(v, Value::Null)) {
            return Err(null_at(i));
        }
        let prefix = Key::encode_index_prefix(cols, eq)?;
        let after_prefix = || prefix.succ().map_or(Bound::Unbounded, Bound::Excluded);
        if m == cols.len() {
            return Ok(Self {
                lower: Bound::Included(prefix.clone()),
                upper: after_prefix(),
            });
        }
        // `prefix ‖ component(v)` for a bound value on column `m`.
        let with = |v: &Value| -> Result<Key> {
            if matches!(v, Value::Null) {
                return Err(null_at(m));
            }
            let mut tuple = eq.to_vec();
            tuple.push(v.clone());
            Key::encode_index_prefix(&cols[..=m], &tuple)
        };
        let (lower_bound, upper_bound) = if cols[m].desc {
            // Descending column: larger logical values encode to smaller keys, and nullable NULLs
            // encode to `0xFF` (above all present values starting with `0xFE`).
            let enc_lower = match upper {
                Bound::Unbounded if m == 0 => Bound::Unbounded,
                Bound::Unbounded => Bound::Included(prefix.clone()),
                Bound::Included(v) => Bound::Included(with(v)?),
                Bound::Excluded(v) => {
                    let k = with(v)?;
                    match k.succ() {
                        Some(s) => Bound::Included(s),
                        None => return Ok(Self::empty(k)),
                    }
                }
            };
            let enc_upper = match lower {
                Bound::Unbounded if cols[m].nullable => {
                    // Below the DESC NULLs: `prefix ‖ 0xFF` excluded.
                    let mut bytes = prefix.as_bytes().to_vec();
                    bytes.push(0xFF);
                    Bound::Excluded(Key::from_bytes(&bytes))
                }
                Bound::Unbounded => after_prefix(),
                Bound::Excluded(v) => Bound::Excluded(with(v)?),
                Bound::Included(v) => with(v)?.succ().map_or(Bound::Unbounded, Bound::Excluded),
            };
            (enc_lower, enc_upper)
        } else {
            let enc_upper = match upper {
                Bound::Unbounded => after_prefix(),
                Bound::Excluded(v) => Bound::Excluded(with(v)?),
                Bound::Included(v) => with(v)?.succ().map_or(Bound::Unbounded, Bound::Excluded),
            };
            let enc_lower = match lower {
                Bound::Unbounded if cols[m].nullable => {
                    // Above the NULLs: `prefix ‖ 0x01` (the present marker).
                    let mut bytes = prefix.as_bytes().to_vec();
                    bytes.push(0x01);
                    Bound::Included(Key::from_bytes(&bytes))
                }
                Bound::Unbounded if m == 0 => Bound::Unbounded,
                Bound::Unbounded => Bound::Included(prefix.clone()),
                Bound::Included(v) => Bound::Included(with(v)?),
                Bound::Excluded(v) => {
                    let k = with(v)?;
                    match k.succ() {
                        Some(s) => Bound::Included(s),
                        None => return Ok(Self::empty(k)),
                    }
                }
            };
            (enc_lower, enc_upper)
        };
        Ok(Self {
            lower: lower_bound,
            upper: upper_bound,
        })
    }

    /// Every ordered-index entry over `cols` whose first `eq.len()` components equal `eq`,
    /// whatever its later components hold, **NULLs of the next column included** (review of
    /// items 10–11, L-d). It differs from [`Self::index`]`(cols, eq, Unbounded, Unbounded)`,
    /// which starts above a nullable next column's NULLs (a range bound never matches NULL,
    /// so only a range conjunct may exclude them); the two agree when `eq` covers every
    /// column or the next column is not nullable. An empty `eq` is every entry.
    ///
    /// # Errors
    ///
    /// `ArityMismatch` if `eq` is longer than `cols`; `NullViolation` (naming the position)
    /// for NULL in `eq`; `TypeMismatch` as [`Key::encode_index`].
    pub fn index_prefix(cols: &[IndexColumn], eq: &[Value]) -> Result<Self> {
        if eq.len() > cols.len() {
            return Err(Error::ArityMismatch {
                expected: cols.len(),
                actual: eq.len(),
            });
        }
        if let Some(i) = eq.iter().position(|v| matches!(v, Value::Null)) {
            return Err(Error::NullViolation {
                column: crate::ids::ColumnId::new(u16::try_from(i).unwrap_or(u16::MAX)),
            });
        }
        if eq.is_empty() {
            return Ok(Self::all());
        }
        let prefix = Key::encode_index_prefix(&cols[..eq.len()], eq)?;
        Ok(Self {
            upper: prefix.succ().map_or(Bound::Unbounded, Bound::Excluded),
            lower: Bound::Included(prefix),
        })
    }

    /// The range of ordered-index entries over `cols` whose first `eq.len()` components equal
    /// `eq` and whose encoded key bytes lie strictly or inclusively on one side (`dir_above`:
    /// greater than when `true`, less than when `false`) of the non-null tuple prefix
    /// `eq ‖ tail`, excluding NULLs of `cols[eq.len()]`.
    ///
    /// Used for composite keyset pagination bounds where every component of `tail` agrees on
    /// encoded-key direction (including mixed `ASC`/`DESC` columns).
    ///
    /// # Errors
    ///
    /// `ArityMismatch` if `tail` is empty or `eq.len() + tail.len() > cols.len()`;
    /// `NullViolation` for NULL in `eq` or `tail`; `TypeMismatch` as [`Key::encode_index`].
    pub fn index_tuple(
        cols: &[IndexColumn],
        eq: &[Value],
        tail: &[Value],
        dir_above: bool,
        inclusive: bool,
    ) -> Result<Self> {
        let m = eq.len();
        let d = tail.len();
        if d == 0 || m + d > cols.len() {
            return Err(Error::ArityMismatch {
                expected: cols.len(),
                actual: m + d,
            });
        }
        let null_at = |i: usize| Error::NullViolation {
            column: crate::ids::ColumnId::new(u16::try_from(i).unwrap_or(u16::MAX)),
        };
        if let Some(i) = eq.iter().position(|v| matches!(v, Value::Null)) {
            return Err(null_at(i));
        }
        if let Some(i) = tail.iter().position(|v| matches!(v, Value::Null)) {
            return Err(null_at(m + i));
        }
        let prefix = Key::encode_index_prefix(&cols[..m], eq)?;
        let after_prefix = || prefix.succ().map_or(Bound::Unbounded, Bound::Excluded);
        let mut full = Vec::with_capacity(m + d);
        full.extend_from_slice(eq);
        full.extend_from_slice(tail);
        let enc = Key::encode_index_prefix(&cols[..m + d], &full)?;
        let (lower, upper) = if dir_above {
            let enc_lower = if inclusive {
                Bound::Included(enc)
            } else {
                match enc.succ() {
                    Some(s) => Bound::Included(s),
                    None => return Ok(Self::empty(enc)),
                }
            };
            let enc_upper = if cols[m].nullable && cols[m].desc {
                let mut bytes = prefix.as_bytes().to_vec();
                bytes.push(0xFF);
                Bound::Excluded(Key::from_bytes(&bytes))
            } else {
                after_prefix()
            };
            (enc_lower, enc_upper)
        } else {
            let enc_upper = if inclusive {
                enc.succ().map_or(Bound::Unbounded, Bound::Excluded)
            } else {
                Bound::Excluded(enc)
            };
            let enc_lower = if cols[m].nullable && !cols[m].desc {
                let mut bytes = prefix.as_bytes().to_vec();
                bytes.push(0x01);
                Bound::Included(Key::from_bytes(&bytes))
            } else if m == 0 {
                Bound::Unbounded
            } else {
                Bound::Included(prefix)
            };
            (enc_lower, enc_upper)
        };
        Ok(Self { lower, upper })
    }

    /// The intersection of `self` and `other`. If the two ranges do not overlap, the returned
    /// range satisfies [`Self::is_empty`].
    pub fn intersect(&self, other: &Self) -> Self {
        let (lower, upper) =
            intersect_bounds((&self.lower, &self.upper), (&other.lower, &other.upper));
        Self { lower, upper }
    }

    /// Whether no key can be in the range: lower above upper, or equal bounds with an excluded
    /// side. Checked before any `BTreeMap::range` call, which panics on such bounds.
    pub fn is_empty(&self) -> bool {
        is_empty_bounds(&self.lower, &self.upper)
    }

    /// Translates a primary-key [`KeyRange`] (over prefix-free encoded PKs) into the equivalent
    /// range over ordered-index entries `enc(pk) || seq_be_8` (`ADR-0090`).
    ///
    /// Because every full-length index entry is strictly longer than `enc(pk)`:
    /// - `Lower::Excluded(k)` becomes `Included(k.succ())` (or empty if `k` is all `0xFF`),
    /// - `Upper::Included(k)` becomes `Excluded(k.succ())` (or `Unbounded` if `k` is all `0xFF`),
    /// - `Lower::Included(k)` and `Upper::Excluded(k)` remain unchanged.
    #[must_use]
    pub fn to_index_range(&self) -> Self {
        let (lower, upper) = to_index_bounds(&self.lower, &self.upper, Key::succ);
        Self { lower, upper }
    }

    /// Whether `key` is in the range.
    pub fn contains(&self, key: &Key) -> bool {
        contains_bounds(&self.lower, &self.upper, key)
    }

    /// The bounds as a `BTreeMap::range` argument. Only valid for a non-empty range.
    pub fn bounds(&self) -> (Bound<&Key>, Bound<&Key>) {
        (self.lower.as_ref(), self.upper.as_ref())
    }
}

pub(crate) fn intersect_bounds<T: Ord + Clone>(
    a: (&Bound<T>, &Bound<T>),
    b: (&Bound<T>, &Bound<T>),
) -> (Bound<T>, Bound<T>) {
    let lower = match (a.0, b.0) {
        (Bound::Unbounded, x) | (x, Bound::Unbounded) => x.clone(),
        (Bound::Included(x), Bound::Included(y)) => Bound::Included(x.max(y).clone()),
        (Bound::Excluded(x), Bound::Excluded(y)) => Bound::Excluded(x.max(y).clone()),
        (Bound::Included(x), Bound::Excluded(y)) => {
            if x > y {
                Bound::Included(x.clone())
            } else {
                Bound::Excluded(y.clone())
            }
        }
        (Bound::Excluded(x), Bound::Included(y)) => {
            if y > x {
                Bound::Included(y.clone())
            } else {
                Bound::Excluded(x.clone())
            }
        }
    };
    let upper = match (a.1, b.1) {
        (Bound::Unbounded, x) | (x, Bound::Unbounded) => x.clone(),
        (Bound::Included(x), Bound::Included(y)) => Bound::Included(x.min(y).clone()),
        (Bound::Excluded(x), Bound::Excluded(y)) => Bound::Excluded(x.min(y).clone()),
        (Bound::Included(x), Bound::Excluded(y)) => {
            if x < y {
                Bound::Included(x.clone())
            } else {
                Bound::Excluded(y.clone())
            }
        }
        (Bound::Excluded(x), Bound::Included(y)) => {
            if y < x {
                Bound::Included(y.clone())
            } else {
                Bound::Excluded(x.clone())
            }
        }
    };
    (lower, upper)
}

pub(crate) fn is_empty_bounds<T: Ord>(lower: &Bound<T>, upper: &Bound<T>) -> bool {
    match (lower, upper) {
        (Bound::Unbounded, _) | (_, Bound::Unbounded) => false,
        (Bound::Included(l), Bound::Included(u)) => l > u,
        (Bound::Included(l) | Bound::Excluded(l), Bound::Included(u) | Bound::Excluded(u)) => {
            l >= u
        }
    }
}

pub(crate) fn to_index_bounds<T: Ord + Clone>(
    lower: &Bound<T>,
    upper: &Bound<T>,
    succ: impl Fn(&T) -> Option<T>,
) -> (Bound<T>, Bound<T>) {
    if is_empty_bounds(lower, upper) {
        return (lower.clone(), upper.clone());
    }
    let out_lower = match lower {
        Bound::Unbounded => Bound::Unbounded,
        Bound::Included(k) => Bound::Included(k.clone()),
        Bound::Excluded(k) => match succ(k) {
            Some(s) => Bound::Included(s),
            None => return (Bound::Excluded(k.clone()), Bound::Excluded(k.clone())),
        },
    };
    let out_upper = match upper {
        Bound::Unbounded => Bound::Unbounded,
        Bound::Excluded(k) => Bound::Excluded(k.clone()),
        Bound::Included(k) => succ(k).map_or(Bound::Unbounded, Bound::Excluded),
    };
    (out_lower, out_upper)
}

pub(crate) fn contains_bounds<T: Ord>(lower: &Bound<T>, upper: &Bound<T>, key: &T) -> bool {
    let above = match lower {
        Bound::Unbounded => true,
        Bound::Included(l) => key >= l,
        Bound::Excluded(l) => key > l,
    };
    let below = match upper {
        Bound::Unbounded => true,
        Bound::Included(u) => key <= u,
        Bound::Excluded(u) => key < u,
    };
    above && below
}

/// A range of ordered-index entries (ADR-0029): a [`KeyRange`] of entry bytes, built by
/// [`KeyRange::index`]. Entries carry a `RowId` suffix, so a range bound on a tuple prefix
/// bounds every entry extending it.
pub type IndexKeyRange = KeyRange;

#[cfg(test)]
mod tests {
    use super::*;
    use Bound::{Excluded, Included, Unbounded};

    mod encoded {
        use alloc::collections::BTreeSet;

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
            #![proptest_config(ProptestConfig { cases: 1024, ..rizzdb_seed::proptest_config() })]

            /// Every bound kind × prefix length against a brute-force filter over the tuples,
            /// through `contains` and through `BTreeSet::range` on a non-empty range.
            #[test]
            fn ranges_equal_the_prefix_filter((types, keys, [(lk, _, lp), (uk, _, up)]) in case()) {
                let (lower, upper) = (bound(lk, &lp), bound(uk, &up));
                let range = KeyRange::from_typed_values(&types, lower, upper).unwrap();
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
                let prefix = KeyRange::prefix_typed(&types, &lp).unwrap();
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
            let r = KeyRange::from_typed_values(&two, Excluded(&max), Unbounded).unwrap();
            assert!(r.is_empty());
            let k = |a: i64, b: i64| Key::encode_typed(&two, &[int(a), int(b)]).unwrap();
            assert!(!r.contains(&k(i64::MAX, i64::MAX)));
            let r = KeyRange::from_typed_values(&two, Unbounded, Included(&max)).unwrap();
            assert_eq!(r.upper, Unbounded);
            assert!(r.contains(&k(i64::MAX, i64::MAX)));
            let r = KeyRange::prefix_typed(&two, &max).unwrap();
            assert_eq!(r.upper, Unbounded);
            assert!(r.contains(&k(i64::MAX, 0)) && !r.contains(&k(i64::MAX - 1, i64::MAX)));
            // The empty range with an upper bound still checks the upper bound's values.
            assert!(matches!(
                KeyRange::from_typed_values(&two, Excluded(&max), Included(&[Value::Null])),
                Err(Error::NullViolation { .. })
            ));
            // Full length: ordinary bounds.
            let one = [DataType::Int64];
            let r = KeyRange::from_typed_values(&one, Excluded(&max), Unbounded).unwrap();
            assert!(!r.is_empty() && !r.contains(&k(0, 0)));
            assert_eq!(r.lower, Excluded(Key::encode_typed(&one, &max).unwrap()));
            let r = KeyRange::from_typed_values(&one, Unbounded, Included(&max)).unwrap();
            assert_eq!(r.upper, Included(Key::encode_typed(&one, &max).unwrap()));
        }

        #[test]
        fn emptiness_and_errors() {
            let t = [DataType::Int64, DataType::Text];
            let r = |l: Bound<&[Value]>, u: Bound<&[Value]>| {
                KeyRange::from_typed_values(&t, l, u).unwrap()
            };
            let five = [int(5)];
            assert!(!r(Included(&five), Included(&five)).is_empty());
            assert!(r(Included(&five), Excluded(&five)).is_empty());
            assert!(r(Excluded(&five), Included(&five)).is_empty());
            assert!(r(Excluded(&five), Excluded(&five)).is_empty());
            assert!(r(Included(&[int(7)]), Included(&five)).is_empty());
            assert!(!KeyRange::all().is_empty());
            assert!(KeyRange::all().contains(&Key::from_bytes(&[])));
            for bad in [&[][..], &[int(1), Value::text("a"), int(2)][..]] {
                assert!(matches!(
                    KeyRange::from_typed_values(&t, Included(bad), Unbounded),
                    Err(Error::ArityMismatch { expected: 2, .. })
                ));
                assert!(matches!(
                    KeyRange::prefix_typed(&t, bad),
                    Err(Error::ArityMismatch { expected: 2, .. })
                ));
            }
            assert!(matches!(
                KeyRange::from_typed_values(&t, Unbounded, Excluded(&[Value::text("a")])),
                Err(Error::TypeMismatch { .. })
            ));
        }
    }

    /// Ordered-index ranges (`KeyRange::index`).
    mod index {
        use proptest::prelude::*;

        use core::ops::RangeBounds;

        use super::*;
        use crate::ids::RowId;
        use crate::key::tests::{index_column, index_value};

        type Case = (
            Vec<IndexColumn>,
            Vec<(Vec<Value>, u64)>,
            usize,
            (u8, Value),
            (u8, Value),
        );

        /// Index columns of arity 1–3, entries over them, an equality prefix length `m`, and two
        /// bounds (kind 0 unbounded, 1 included, 2 excluded) on column `m`'s values.
        fn case() -> impl Strategy<Value = Case> {
            prop::collection::vec(index_column(), 1..=3).prop_flat_map(|cols| {
                let tuple = cols.iter().map(|c| index_value(*c)).collect::<Vec<_>>();
                let n = cols.len();
                (
                    Just(cols.clone()),
                    prop::collection::vec((tuple, 0u64..4), 1..24),
                    0..n,
                )
                    .prop_flat_map(move |(cols, entries, m)| {
                        let not_null = |c: IndexColumn| {
                            index_value(IndexColumn {
                                nullable: false,
                                ..c
                            })
                        };
                        let bound = (0u8..3, not_null(cols[m]));
                        (Just(cols), Just(entries), Just(m), bound.clone(), bound)
                    })
            })
        }

        fn bound(kind: u8, v: &Value) -> Bound<&Value> {
            match kind {
                0 => Bound::Unbounded,
                1 => Bound::Included(v),
                _ => Bound::Excluded(v),
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig { cases: 1024, ..rizzdb_seed::proptest_config() })]

            /// The byte range holds exactly the entries whose first `m` components equal the
            /// first entry's and whose component `m` is non-NULL and within the bounds.
            #[test]
            fn index_range_equals_the_filter(
                (cols, entries, m, (lk, lv), (uk, uv)) in case()
            ) {
                let eq: Vec<Value> = entries[0].0[..m].to_vec();
                prop_assume!(eq.iter().all(|v| !matches!(v, Value::Null)));
                let (lower, upper) = (bound(lk, &lv), bound(uk, &uv));
                let range = KeyRange::index(&cols, &eq, lower, upper).unwrap();
                for (tuple, seq) in &entries {
                    let key = Key::encode_index(&cols, tuple, RowId::new(*seq)).unwrap();
                    let v = &tuple[m];
                    let expected = tuple[..m] == eq[..]
                        && !matches!(v, Value::Null)
                        && (lower, upper).contains(v);
                    let got = !range.is_empty() && range.contains(&key);
                    prop_assert_eq!(got, expected, "{:?} {} in {:?}", tuple, seq, range);
                }
            }

            /// `eq` over every column is the tuple's entries, whatever their rows.
            #[test]
            fn full_equality_is_the_tuple(
                (cols, entries, _m, _l, _u) in case()
            ) {
                let eq = entries[0].0.clone();
                prop_assume!(eq.iter().all(|v| !matches!(v, Value::Null)));
                let range =
                    KeyRange::index(&cols, &eq, Bound::Unbounded, Bound::Unbounded).unwrap();
                for (tuple, seq) in &entries {
                    let key = Key::encode_index(&cols, tuple, RowId::new(*seq)).unwrap();
                    prop_assert_eq!(range.contains(&key), *tuple == eq);
                }
            }
        }

        #[test]
        fn index_range_errors() {
            let c = IndexColumn {
                data_type: DataType::Int64,
                nullable: true,
                desc: false,
            };
            let one = Value::Int64(1);
            assert!(matches!(
                KeyRange::index(
                    &[c],
                    core::slice::from_ref(&one),
                    Bound::Included(&one),
                    Bound::Unbounded
                ),
                Err(Error::ArityMismatch { .. })
            ));
            assert!(matches!(
                KeyRange::index(&[c, c], &[Value::Null], Bound::Unbounded, Bound::Unbounded),
                Err(Error::NullViolation { .. })
            ));
            assert!(matches!(
                KeyRange::index(&[c], &[], Bound::Included(&Value::Null), Bound::Unbounded),
                Err(Error::NullViolation { .. })
            ));
            // An excluded lower bound on the all-0xFF encoding is the empty range.
            let n = IndexColumn {
                data_type: DataType::Int64,
                nullable: false,
                desc: false,
            };
            let max = Value::Int64(i64::MAX);
            let r = KeyRange::index(&[n], &[], Bound::Excluded(&max), Bound::Unbounded).unwrap();
            assert!(r.is_empty());
            // For a DESC non-nullable Int64 column, i64::MIN encodes to all-0xFF, so `< i64::MIN` is empty.
            let nd = IndexColumn {
                data_type: DataType::Int64,
                nullable: false,
                desc: true,
            };
            let min = Value::Int64(i64::MIN);
            let rd = KeyRange::index(&[nd], &[], Bound::Unbounded, Bound::Excluded(&min)).unwrap();
            assert!(rd.is_empty());
        }

        /// Review of items 10–11 (L-d): `index_prefix` holds the NULLs of a nullable next
        /// column, `index(eq, Unbounded, Unbounded)` excludes them (both ASC and DESC).
        #[test]
        fn index_prefix_keeps_the_next_columns_nulls() {
            for desc in [false, true] {
                let c = |nullable| IndexColumn {
                    data_type: DataType::Int64,
                    nullable,
                    desc,
                };
                let cols = [c(false), c(true)];
                let entry = |a: i64, b: Option<i64>| {
                    Key::encode_index_prefix(
                        &cols,
                        &[Value::Int64(a), b.map_or(Value::Null, Value::Int64)],
                    )
                    .unwrap()
                };
                let eq = [Value::Int64(5)];
                let prefix = KeyRange::index_prefix(&cols, &eq).unwrap();
                let ranged =
                    KeyRange::index(&cols, &eq, Bound::Unbounded, Bound::Unbounded).unwrap();
                assert!(prefix.contains(&entry(5, None)) && !ranged.contains(&entry(5, None)));
                for r in [&prefix, &ranged] {
                    assert!(
                        r.contains(&entry(5, Some(i64::MIN))) && r.contains(&entry(5, Some(3)))
                    );
                    assert!(!r.contains(&entry(4, Some(3))) && !r.contains(&entry(6, None)));
                }
                assert_eq!(KeyRange::index_prefix(&cols, &[]).unwrap(), KeyRange::all());
                assert!(matches!(
                    KeyRange::index_prefix(&cols, &[Value::Null]),
                    Err(Error::NullViolation { .. })
                ));
                assert!(matches!(
                    KeyRange::index_prefix(&[c(false)], &[Value::Int64(1), Value::Int64(2)]),
                    Err(Error::ArityMismatch { .. })
                ));
            }
        }

        #[test]
        fn intersect_and_index_tuple_match_lexicographic_order() {
            let k = |n: i64| Key::encode_typed(&[DataType::Int64], &[Value::Int64(n)]).unwrap();
            let r1 = KeyRange {
                lower: Bound::Included(k(2)),
                upper: Bound::Included(k(8)),
            };
            let r2 = KeyRange {
                lower: Bound::Excluded(k(2)),
                upper: Bound::Excluded(k(8)),
            };
            let inter = r1.intersect(&r2);
            assert_eq!(inter, r2);
            assert!(!inter.is_empty());
            assert!(!inter.contains(&k(2)));
            assert!(inter.contains(&k(5)));
            assert!(!inter.contains(&k(8)));
            // Touching Included/Excluded bounds produce an empty range.
            let left = KeyRange {
                lower: Bound::Unbounded,
                upper: Bound::Included(k(5)),
            };
            let right = KeyRange {
                lower: Bound::Excluded(k(5)),
                upper: Bound::Unbounded,
            };
            assert!(left.intersect(&right).is_empty());

            // Test KeyRange::index_tuple across ASC/ASC, DESC/DESC, and mixed DESC/ASC with NULLs
            // and an optional leading eq prefix.
            for (d0, d1) in [(false, false), (true, true), (true, false), (false, true)] {
                for nullable0 in [false, true] {
                    let cols = [
                        IndexColumn {
                            data_type: DataType::Int64,
                            nullable: false,
                            desc: false,
                        },
                        IndexColumn {
                            data_type: DataType::Int64,
                            nullable: nullable0,
                            desc: d0,
                        },
                        IndexColumn {
                            data_type: DataType::Int64,
                            nullable: true,
                            desc: d1,
                        },
                    ];
                    let sample_vals: Vec<Option<i64>> = if nullable0 {
                        vec![None, Some(-1), Some(0), Some(1), Some(2)]
                    } else {
                        vec![Some(-1), Some(0), Some(1), Some(2)]
                    };
                    let mut entries = Vec::new();
                    for cat in [0i64, 1, 2] {
                        for &a in &sample_vals {
                            for b in [None, Some(0i64), Some(10), Some(20)] {
                                let tuple = vec![
                                    Value::Int64(cat),
                                    a.map_or(Value::Null, Value::Int64),
                                    b.map_or(Value::Null, Value::Int64),
                                ];
                                let key =
                                    Key::encode_index(&cols, &tuple, crate::ids::RowId::new(1))
                                        .unwrap();
                                entries.push((cat, a, b, key));
                            }
                        }
                    }
                    let eq = [Value::Int64(1)];
                    let tail = [Value::Int64(1), Value::Int64(10)];
                    for dir_above in [false, true] {
                        for inclusive in [false, true] {
                            let range =
                                KeyRange::index_tuple(&cols, &eq, &tail, dir_above, inclusive)
                                    .unwrap();
                            // Every row strictly/inclusively satisfying the composite predicate on
                            // non-null (a, b) MUST be contained in `range`, and no row with
                            // `cat != 1` or `a IS NULL` may be contained.
                            for &(cat, a, b, ref key) in &entries {
                                let in_r = range.contains(key);
                                if cat != 1 || a.is_none() {
                                    assert!(!in_r, "cat={cat} a={a:?} b={b:?}");
                                    continue;
                                }
                                let a = a.unwrap();
                                let a_strict = if dir_above ^ d0 { a > 1 } else { a < 1 };
                                let b_ok = b.is_some_and(|bv| {
                                    if dir_above ^ d1 {
                                        if inclusive { bv >= 10 } else { bv > 10 }
                                    } else if inclusive {
                                        bv <= 10
                                    } else {
                                        bv < 10
                                    }
                                });
                                let pred_matches = a_strict || (a == 1 && b_ok);
                                if pred_matches {
                                    assert!(
                                        in_r,
                                        "missed matching row cat={cat} a={a} b={b:?} d=({d0},{d1}) dir={dir_above} inc={inclusive}"
                                    );
                                }
                                // When b is non-null, range containment is exact!
                                if b.is_some() {
                                    assert_eq!(
                                        in_r, pred_matches,
                                        "mismatch cat={cat} a={a} b={b:?} d=({d0},{d1}) dir={dir_above} inc={inclusive}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
