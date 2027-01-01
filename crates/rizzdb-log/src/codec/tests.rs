use super::filter::*;
use super::primitives::*;
use super::records::*;
use super::*;
use crate::record::{CatalogChange, CatalogRecord, CommitRecord, MutationOp, Record, RowMutation};
use rizzdb_core::{
    CatalogVersion, CheckConstraint, Column, ColumnDef, ColumnId, DataType, Date, IndexDef,
    IndexId, IndexKind, Json, MAX_KEY_COLUMNS, Row, RowId, SchemaChange, TableConstraints,
    TableDef, TableId, TableStorage, Timestamp, TimestampMicros, TxnId, Value,
};

#[cfg(test)]
pub(crate) mod strategies {
    //! Proptest strategies shared by the crate's tests.

    use super::*;
    use proptest::prelude::*;

    pub fn value() -> impl Strategy<Value = Value> {
        prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            any::<i64>().prop_map(Value::Int64),
            prop_oneof![
                any::<f64>(),
                Just(f64::NAN),
                Just(-0.0),
                Just(f64::INFINITY)
            ]
            .prop_map(Value::float),
            ".{0,6}".prop_map(|s| Value::text(&s)),
            prop_oneof![Just("{\"b\":[1,2],\"a\":null}"), Just("\"x\""), Just("3.5")]
                .prop_map(|t| Value::Json(Json::parse(t).unwrap())),
            (
                -999_999_999_999_999_999i128..=999_999_999_999_999_999i128,
                0u8..=18
            )
                .prop_map(|(u, s)| Value::decimal(u, s).unwrap()),
            (
                -99_999_999_999_999_999_999_999_999_999_999_999_999i128
                    ..=99_999_999_999_999_999_999_999_999_999_999_999_999i128,
                0u8..=38
            )
                .prop_map(|(u, s)| Value::decimal(u, s).unwrap()),
            (Date::MIN.days()..=Date::MAX.days()).prop_map(|d| Value::date_days(d).unwrap()),
            (TimestampMicros::MIN.micros()..=TimestampMicros::MAX.micros())
                .prop_map(|t| Value::timestamp_micros(t).unwrap()),
        ]
    }

    /// Every data type, decimals of every valid precision and scale.
    pub fn data_type() -> impl Strategy<Value = DataType> {
        prop_oneof![
            Just(DataType::Int64),
            Just(DataType::Float64),
            Just(DataType::Bool),
            Just(DataType::Text),
            Just(DataType::Json),
            (1u8..=38, 0u8..=38).prop_map(|(p, s)| DataType::decimal(p, s.min(p)).unwrap()),
            Just(DataType::Date),
            Just(DataType::Timestamp),
        ]
    }

    pub fn row() -> impl Strategy<Value = Row> {
        prop::collection::vec(value(), 0..5).prop_map(Row::new)
    }

    pub fn table_def() -> impl Strategy<Value = TableDef> {
        let column =
            ("[a-z]{0,4}", data_type(), any::<bool>()).prop_map(|(name, t, nullable)| ColumnDef {
                name,
                data_type: t,
                nullable,
            });
        (
            any::<u32>(),
            "[a-z]{0,6}",
            "[a-z.]{0,6}",
            prop::collection::vec(column, 0..4),
            prop::collection::vec(any::<u16>().prop_map(ColumnId::new), 1..=MAX_KEY_COLUMNS),
            proptest::option::of(any::<u32>().prop_map(IndexId::new)),
        )
            .prop_map(
                |(id, schema, name, columns, primary_key, primary_key_index)| TableDef {
                    id: TableId::new(id),
                    name: rizzdb_core::ObjectName::new(schema, name),
                    columns,
                    primary_key,
                    primary_key_index,
                    storage: Default::default(),
                    evolution: Default::default(),
                    constraints: Default::default(),
                },
            )
    }

    /// A mutation of a record at `commit_ts`: a put, a delete or a canonical patch
    /// (`0 < base_ts < commit_ts`, 1–3 strictly ascending slots), the latter only above 1.
    pub fn mutation(commit_ts: u64) -> impl Strategy<Value = RowMutation> {
        let patch = (
            1..commit_ts.max(2),
            prop::collection::btree_map(any::<u16>(), value(), 1..4),
        )
            .prop_map(|(base_ts, slots)| MutationOp::Patch {
                base_ts: Timestamp::new(base_ts),
                slots: slots
                    .into_iter()
                    .map(|(c, v)| (ColumnId::new(c), v))
                    .collect(),
            });
        let op = if commit_ts > 1 {
            prop_oneof![
                row().prop_map(MutationOp::Put),
                Just(MutationOp::Delete),
                patch
            ]
            .boxed()
        } else {
            prop_oneof![row().prop_map(MutationOp::Put), Just(MutationOp::Delete)].boxed()
        };
        (any::<u32>(), any::<u64>(), op).prop_map(|(table, sequence, op)| RowMutation {
            table: TableId::new(table),
            row_id: RowId::new(sequence),
            op,
        })
    }

    pub fn record() -> impl Strategy<Value = Record> {
        prop_oneof![
            (any::<u64>(), any::<u64>(), any::<u64>())
                .prop_flat_map(|(ts, txn, cv)| (
                    Just((ts, txn, cv)),
                    prop::collection::vec(mutation(ts), 0..4)
                ))
                .prop_map(|((ts, txn, cv), mutations)| Record::Commit(CommitRecord {
                    commit_ts: Timestamp::new(ts),
                    txn_id: TxnId::new(txn),
                    catalog_version: CatalogVersion::new(cv),
                    mutations,
                })),
            (any::<u64>(), any::<u64>(), table_def()).prop_map(|(ts, cv, def)| Record::Catalog(
                CatalogRecord {
                    commit_ts: Timestamp::new(ts),
                    catalog_version: CatalogVersion::new(cv),
                    change: CatalogChange::CreateTable(def),
                }
            )),
            (
                any::<u64>(),
                any::<u64>(),
                any::<u32>(),
                "[a-z]{0,4}",
                any::<u32>(),
                index_kind()
            )
                .prop_map(|(ts, cv, id, name, table, kind)| Record::Catalog(
                    CatalogRecord {
                        commit_ts: Timestamp::new(ts),
                        catalog_version: CatalogVersion::new(cv),
                        change: CatalogChange::CreateIndex(IndexDef {
                            id: IndexId::new(id),
                            name,
                            table: TableId::new(table),
                            kind,
                        }),
                    }
                )),
            // Readiness, failures, and drops.
            (any::<u64>(), any::<u64>(), any::<u32>(), 0u8..3, ".{0,16}").prop_map(
                |(ts, cv, id, kind, reason)| {
                    Record::Catalog(CatalogRecord {
                        commit_ts: Timestamp::new(ts),
                        catalog_version: CatalogVersion::new(cv),
                        change: match kind {
                            0 => CatalogChange::DropIndex {
                                index: IndexId::new(id),
                            },
                            1 => CatalogChange::IndexReady {
                                index: IndexId::new(id),
                            },
                            _ => CatalogChange::IndexFailed {
                                index: IndexId::new(id),
                                reason,
                            },
                        },
                    })
                },
            ),
            // The three schema changes.
            (any::<u64>(), any::<u64>(), any::<u32>(), schema_change()).prop_map(
                |(ts, cv, table, change)| Record::Catalog(CatalogRecord {
                    commit_ts: Timestamp::new(ts),
                    catalog_version: CatalogVersion::new(cv),
                    change: CatalogChange::AlterTable {
                        table: TableId::new(table),
                        change,
                    },
                })
            ),
        ]
    }

    /// Both index kinds (an ordered index with 0–16 columns: the codec checks
    /// structure only).
    pub fn index_kind() -> impl Strategy<Value = IndexKind> {
        prop_oneof![
            // 1–16 positions, each unbanded or with 1–3 tagged bounds; the bounds are
            // strictly ascending values of one variant (`from_decoded`'s
            // type-free rules; the catalog checks the column type).
            prop::collection::vec(
                (
                    any::<u16>(),
                    prop::option::of(prop::collection::btree_set(value(), 1..=3).prop_map(|set| {
                        // A `BTreeSet` iterates ascending; keep the first value's variant.
                        let first = set.first().map(std::mem::discriminant);
                        set.into_iter()
                            .filter(|v| Some(std::mem::discriminant(v)) == first)
                            .collect::<Vec<_>>()
                    }))
                ),
                1..=16
            )
            .prop_map(|ps| IndexKind::Bitmap {
                columns: ps
                    .into_iter()
                    .map(|(c, bounds)| rizzdb_core::BitmapColumn {
                        column: ColumnId::new(c),
                        bands: bounds.map(|b| rizzdb_core::Bands::from_decoded(b).unwrap()),
                    })
                    .collect(),
            }),
            (
                prop::collection::vec((any::<u16>(), any::<bool>()), 0..=16),
                any::<bool>(),
            )
                .prop_map(|(cols, unique)| {
                    let (columns, desc): (Vec<_>, Vec<_>) =
                        cols.into_iter().map(|(c, d)| (ColumnId::new(c), d)).unzip();
                    IndexKind::ordered_plain(columns, desc, unique)
                }),
        ]
    }

    pub fn schema_change() -> impl Strategy<Value = SchemaChange> {
        let column =
            ("[a-z]{0,4}", data_type(), any::<bool>()).prop_map(|(name, t, nullable)| ColumnDef {
                name,
                data_type: t,
                nullable,
            });
        prop_oneof![
            (column, value())
                .prop_map(|(column, default)| SchemaChange::AddColumn { column, default }),
            (any::<u16>(), "[a-z]{0,4}").prop_map(|(c, name)| SchemaChange::RenameColumn {
                column: ColumnId::new(c),
                name
            }),
            any::<u16>().prop_map(|c| SchemaChange::DropColumn {
                column: ColumnId::new(c)
            }),
        ]
    }
}

#[cfg(test)]
mod unit_tests {
    use super::strategies::*;
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(rizzdb_seed::proptest_config())]

        #[test]
        fn row_len_is_the_encoded_length(values in prop::collection::vec(value(), 0..6)) {
            let row = Row::new(values);
            let mut w = Writer::new();
            put_row(&mut w, &row);
            prop_assert_eq!(row_len(&row), w.into_bytes().len());
        }

        /// `check_row` accepts exactly what `get_row` accepts: an encoded row, and the same
        /// bytes with one changed, cut short or followed by another.
        #[test]
        fn check_row_accepts_what_get_row_accepts(
            values in prop::collection::vec(value(), 0..6),
            at in any::<prop::sample::Index>(),
            byte in any::<u8>(),
            cut in any::<bool>(),
        ) {
            let mut w = Writer::new();
            put_row(&mut w, &Row::new(values));
            let good = w.into_bytes();
            let mut changed = good.clone();
            let i = at.index(changed.len());
            if cut {
                changed.truncate(i);
            } else {
                changed[i] = byte;
            }
            let mut longer = good.clone();
            longer.push(byte);
            for bytes in [good, changed, longer] {
                let decode = {
                    let mut r = Reader::new(&bytes);
                    get_row(&mut r).and_then(|_| r.finish())
                };
                let check = {
                    let mut r = Reader::new(&bytes);
                    check_row(&mut r).and_then(|()| r.finish())
                };
                prop_assert_eq!(decode.is_ok(), check.is_ok(), "{:?} / {:?}", decode, check);
            }
        }

        /// The projected decode of a walked row equals the whole row's slots, for any slots
        /// (repeated, out of order, beyond the row).
        #[test]
        fn walked_row_slots_are_the_rows(
            values in prop::collection::vec(value(), 0..8),
            slots in prop::collection::vec(0usize..10, 0..5),
        ) {
            let row = Row::new(values);
            let mut w = Writer::new();
            put_row(&mut w, &row);
            let bytes = w.into_bytes();
            prop_assert!(skip_row(&mut Reader::new(&bytes)).is_ok());
            let got = get_walked_row_slots(&mut Reader::new(&bytes), &slots).unwrap();
            let expected: Vec<Option<Value>> =
                slots.iter().map(|s| row.values().get(*s).cloned()).collect();
            prop_assert_eq!(got, expected);
        }

        /// The decode of a walked row into columns appends, per wanted slot, the row's value
        /// to its column, and names the columns of slots beyond the row.
        #[test]
        fn walked_row_slots_into_columns(
            values in prop::collection::vec(prop::option::of(any::<i64>()), 0..8),
            slots in prop::collection::vec(0usize..10, 0..5),
        ) {
            let row = Row::new(values.iter().map(|v| v.map_or(Value::Null, Value::Int64)).collect());
            let mut w = Writer::new();
            put_row(&mut w, &row);
            let bytes = w.into_bytes();
            let mut wanted: Vec<(usize, usize)> =
                slots.iter().enumerate().map(|(c, s)| (*s, c)).collect();
            wanted.sort_unstable();
            let mut cols: Vec<Column> =
                slots.iter().map(|_| Column::empty(DataType::Int64)).collect();
            let mut missing = Vec::new();
            for _ in 0..2 {
                append_walked_row_slots(&mut Reader::new(&bytes), &wanted, &mut cols, &mut missing)
                    .unwrap();
            }
            for (c, s) in slots.iter().enumerate() {
                match row.values().get(*s) {
                    Some(v) => {
                        prop_assert_eq!(cols[c].len(), 2);
                        prop_assert_eq!(&cols[c].get(0), v);
                        prop_assert_eq!(&cols[c].get(1), v);
                    }
                    None => {
                        prop_assert_eq!(cols[c].len(), 0);
                        prop_assert_eq!(missing.iter().filter(|m| **m == c).count(), 2);
                    }
                }
            }
        }

        /// The walk of a row equals a walk value by value (`skip_value`): the same count,
        /// heap bytes and position, or the same error, for a row, each of its prefixes and
        /// the row with a byte changed.
        #[test]
        fn the_walk_of_a_row_equals_the_walk_of_its_values(
            values in prop::collection::vec(value(), 0..8),
            cut in any::<prop::sample::Index>(),
            (at, byte) in (any::<prop::sample::Index>(), any::<u8>()),
        ) {
            let reference = |bytes: &[u8]| {
                let mut r = Reader::new(bytes);
                let walked = (|| {
                    let n = r.count(1)?;
                    let mut heap = 16 + n * std::mem::size_of::<Value>();
                    for _ in 0..n {
                        heap += skip_value(&mut r)?;
                    }
                    Ok::<_, CodecError>((n, heap))
                })();
                (walked, r.remaining())
            };
            let mut w = Writer::new();
            put_row(&mut w, &Row::new(values));
            let bytes = w.into_bytes();
            let mut changed = bytes.clone();
            let i = at.index(changed.len());
            changed[i] = byte;
            for case in [&bytes[..], &bytes[..cut.index(bytes.len() + 1)], &changed[..]] {
                let mut r = Reader::new(case);
                let walked = skip_row(&mut r);
                prop_assert_eq!((walked, r.remaining()), reference(case));
            }
        }

        #[test]
        fn value_round_trip(v in value()) {
            let mut w = Writer::new();
            put_value(&mut w, &v);
            let bytes = w.into_bytes();
            let mut r = Reader::new(&bytes);
            prop_assert_eq!(get_value(&mut r).unwrap(), v);
            prop_assert!(r.finish().is_ok());
        }

        #[test]
        fn table_def_round_trip(def in table_def()) {
            let mut w = Writer::new();
            put_table_def(&mut w, &def);
            let bytes = w.into_bytes();
            let mut r = Reader::new(&bytes);
            prop_assert_eq!(get_table_def(&mut r).unwrap(), def);
            prop_assert!(r.finish().is_ok());
        }

        #[test]
        fn record_round_trip_and_determinism(rec in record()) {
            let bytes = encode_record(&rec);
            prop_assert_eq!(&bytes, &encode_record(&rec.clone()));
            prop_assert_eq!(decode_record(&bytes).unwrap(), rec.clone());
            // Any other payload format byte is rejected.
            for other in [0u8, 1, 6, 7, 8, FORMAT_VERSION + 1, 255] {
                let mut bytes = bytes.clone();
                bytes[0] = other;
                prop_assert!(decode_record(&bytes).is_err());
            }
        }

        #[test]
        fn decoding_arbitrary_bytes_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..200)) {
            let _ = decode_record(&bytes);
            let _ = get_table_def(&mut Reader::new(&bytes));
        }

        #[test]
        fn decoding_mutated_records_never_panics(
            rec in record(), pos in any::<usize>(), byte in any::<u8>()
        ) {
            let mut bytes = encode_record(&rec);
            if !bytes.is_empty() {
                let i = pos % bytes.len();
                bytes[i] = byte;
                let _ = decode_record(&bytes);
                bytes.truncate(i);
                let _ = decode_record(&bytes);
            }
        }
    }

    #[test]
    fn rejects_non_canonical_values() {
        let mut w = Writer::new();
        w.u8(3);
        w.u64((-0.0f64).to_bits());
        assert!(get_value(&mut Reader::new(&w.into_bytes())).is_err());
        let mut w = Writer::new();
        w.u8(5);
        w.str("{ \"a\": 1 }");
        assert_eq!(
            get_value(&mut Reader::new(&w.into_bytes())),
            Err(CodecError::InvalidJson)
        );
    }

    #[test]
    fn rejects_huge_counts_without_allocating() {
        let mut w = Writer::new();
        w.u8(FORMAT_VERSION);
        w.u8(KIND_COMMIT);
        w.u8(KIND_VERSION);
        w.u64(1);
        w.u64(1);
        w.u64(1);
        w.u32(u32::MAX);
        assert!(
            decode_record(&w.into_bytes())
                .unwrap_err()
                .to_string()
                .contains("exceeds")
        );
    }

    #[test]
    fn rejects_trailing_bytes() {
        let rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(1),
            catalog_version: CatalogVersion::new(1),
            change: CatalogChange::CreateTable(TableDef {
                id: TableId::ZERO,
                name: rizzdb_core::ObjectName::in_public("t"),
                columns: vec![],
                primary_key: vec![ColumnId::ZERO],
                primary_key_index: Some(IndexId::ZERO),
                storage: Default::default(),
                evolution: Default::default(),
                constraints: Default::default(),
            }),
        });
        let mut bytes = encode_record(&rec);
        bytes.push(0);
        assert!(
            decode_record(&bytes)
                .unwrap_err()
                .to_string()
                .contains("trailing")
        );
    }

    /// Value tags 6 (`Decimal`: scale, units), 7 (docs/internals/sql-and-types.md),
    /// (`Date`: days `i32`), 8 (`Timestamp`: micros `i64`), and the data-type encoding (tag,
    /// then precision and scale for `Decimal`); out-of-range values and invalid decimal types
    /// are decode errors.
    #[test]
    fn new_type_golden_bytes() {
        let mut w = Writer::new();
        put_value(&mut w, &Value::decimal(-1_250, 2).unwrap());
        put_value(&mut w, &Value::date_days(-2).unwrap());
        put_value(&mut w, &Value::timestamp_micros(7).unwrap());
        let mut expected = vec![6, 2];
        expected.extend_from_slice(&(-1_250i64).to_le_bytes());
        expected.push(7);
        expected.extend_from_slice(&(-2i32).to_le_bytes());
        expected.push(8);
        expected.extend_from_slice(&7i64.to_le_bytes());
        assert_eq!(w.into_bytes(), expected);
        let mut r = Reader::new(&expected);
        for want in [10, 5, 9] {
            let before = r.remaining();
            let v = get_value(&mut r).unwrap();
            assert_eq!(before - r.remaining(), want);
            assert_eq!(value_len(&v), want);
        }
        let mut r = Reader::new(&expected);
        for _ in 0..3 {
            assert_eq!(skip_value(&mut r), Ok(0));
        }

        let mut w = Writer::new();
        for t in [
            DataType::Int64,
            DataType::Json,
            DataType::decimal(14, 2).unwrap(),
            DataType::Date,
            DataType::Timestamp,
        ] {
            put_data_type(&mut w, t);
        }
        let bytes = w.into_bytes();
        assert_eq!(bytes, [0, 4, 5, 14, 2, 6, 7]);
        let mut r = Reader::new(&bytes);
        let decoded: Vec<_> = (0..5).map(|_| get_data_type(&mut r).unwrap()).collect();
        assert_eq!(decoded[2], DataType::decimal(14, 2).unwrap());
        assert_eq!(decoded[4], DataType::Timestamp);

        let reject = |bytes: &[u8]| {
            let mut r = Reader::new(bytes);
            assert!(get_value(&mut r).is_err(), "{bytes:?}");
            let mut r = Reader::new(bytes);
            assert!(skip_value(&mut r).is_err(), "{bytes:?}");
        };
        let mut above = vec![10, 0];
        above.extend_from_slice(&10i128.pow(38).to_le_bytes());
        reject(&above);
        let mut scale = vec![6, 39];
        scale.extend_from_slice(&1i64.to_le_bytes());
        reject(&scale);
        let mut scale128 = vec![10, 39];
        scale128.extend_from_slice(&10i128.pow(20).to_le_bytes());
        reject(&scale128);
        let mut date = vec![7];
        date.extend_from_slice(&(Date::MAX.days() + 1).to_le_bytes());
        reject(&date);
        let mut ts = vec![8];
        ts.extend_from_slice(&(TimestampMicros::MIN.micros() - 1).to_le_bytes());
        reject(&ts);
        reject(&[10]);
        reject(&[11]);
        for bad in [[5, 0, 0], [5, 39, 2], [5, 4, 5]] {
            assert!(get_data_type(&mut Reader::new(&bad)).is_err(), "{bad:?}");
        }
        assert!(get_data_type(&mut Reader::new(&[12])).is_err());

        // Narrow numerics: Int16 (tag 9 / value tag 14), Int32 (tag 10 / value tag 15),
        // Float32 (tag 11 / value tag 16).
        let mut w = Writer::new();
        for t in [DataType::Int16, DataType::Int32, DataType::Float32] {
            put_data_type(&mut w, t);
        }
        let dt_bytes = w.into_bytes();
        assert_eq!(dt_bytes, [9, 10, 11]);
        let mut r = Reader::new(&dt_bytes);
        assert_eq!(get_data_type(&mut r).unwrap(), DataType::Int16);
        assert_eq!(get_data_type(&mut r).unwrap(), DataType::Int32);
        assert_eq!(get_data_type(&mut r).unwrap(), DataType::Float32);

        let mut w = Writer::new();
        put_value(&mut w, &Value::Int16(-32000));
        put_value(&mut w, &Value::Int32(1_000_000));
        put_value(&mut w, &Value::float32(1.5));
        let val_bytes = w.into_bytes();
        let mut r = Reader::new(&val_bytes);
        assert_eq!(get_value(&mut r).unwrap(), Value::Int16(-32000));
        assert_eq!(get_value(&mut r).unwrap(), Value::Int32(1_000_000));
        assert_eq!(get_value(&mut r).unwrap(), Value::float32(1.5));
        assert!(r.finish().is_ok());
    }

    #[test]
    fn golden_bytes_pin_the_format() {
        let mut w = Writer::new();
        for v in [
            Value::Null,
            Value::Bool(true),
            Value::Int64(-2),
            Value::float(1.5),
            Value::text("é"),
        ] {
            put_value(&mut w, &v);
        }
        put_value(&mut w, &Value::Json(Json::parse("[1]").unwrap()));
        let mut expected = vec![0, 1, 1, 2];
        expected.extend_from_slice(&(-2i64).to_le_bytes());
        expected.push(3);
        expected.extend_from_slice(&1.5f64.to_bits().to_le_bytes());
        expected.extend_from_slice(&[4, 2, 0, 0, 0, 0xc3, 0xa9, 5, 3, 0, 0, 0, b'[', b'1', b']']);
        assert_eq!(w.into_bytes(), expected);

        let commit = Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(7),
            txn_id: TxnId::new(8),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: TableId::new(2),
                row_id: RowId::new(3),
                op: MutationOp::Delete,
            }],
        });
        let mut expected = vec![FORMAT_VERSION, 1, 1];
        for n in [7u64, 8, 1] {
            expected.extend_from_slice(&n.to_le_bytes());
        }
        expected.extend_from_slice(&1u32.to_le_bytes());
        expected.extend_from_slice(&2u32.to_le_bytes());
        expected.extend_from_slice(&3u64.to_le_bytes());
        expected.push(1);
        assert_eq!(encode_record(&commit), expected);

        let catalog = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(1),
            catalog_version: CatalogVersion::new(1),
            change: CatalogChange::CreateTable(TableDef {
                id: TableId::ZERO,
                name: rizzdb_core::ObjectName::in_public("t"),
                columns: vec![ColumnDef {
                    name: "k".to_owned(),
                    data_type: DataType::Json,
                    nullable: true,
                }],
                primary_key: vec![ColumnId::ZERO],
                primary_key_index: Some(IndexId::ZERO),
                storage: Default::default(),
                evolution: Default::default(),
                constraints: Default::default(),
            }),
        });
        let mut expected = vec![FORMAT_VERSION, 2, 1];
        expected.extend_from_slice(&1u64.to_le_bytes());
        expected.extend_from_slice(&1u64.to_le_bytes());
        expected.push(0);
        expected.extend_from_slice(&[
            0, 0, 0, 0, 6, 0, 0, 0, b'p', b'u', b'b', b'l', b'i', b'c', 1, 0, 0, 0, b't', 1, 0, 0,
            0, 1, 0, 0, 0, b'k', 4, 1, 1, 0, 0, 1, 0, 0, 0, 0,
        ]);
        assert_eq!(encode_record(&catalog), expected);
    }

    /// A `CreateTable` with a composite key of new types (docs/internals/storage-and-wal.md) encodes
    /// `key_count: u8`, then the key column ids (`u16` each), in key order; a key count of 0
    /// or above 16 is a decode error.
    #[test]
    fn composite_key_create_table_golden_bytes() {
        let column = |name: &str, data_type| ColumnDef {
            name: name.to_owned(),
            data_type,
            nullable: false,
        };
        let def = TableDef {
            id: TableId::new(1),
            name: rizzdb_core::ObjectName::in_public("l"),
            columns: vec![
                column("d", DataType::Date),
                column("p", DataType::decimal(12, 2).unwrap()),
                column("n", DataType::Int64),
            ],
            primary_key: vec![ColumnId::new(2), ColumnId::ZERO, ColumnId::new(1)],
            primary_key_index: Some(IndexId::new(3)),
            storage: Default::default(),
            evolution: Default::default(),
            constraints: Default::default(),
        };
        assert_eq!(def.validate(), Ok(()));
        let catalog = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(1),
            catalog_version: CatalogVersion::new(2),
            change: CatalogChange::CreateTable(def.clone()),
        });
        let mut expected = vec![FORMAT_VERSION, 2, 1];
        expected.extend_from_slice(&1u64.to_le_bytes());
        expected.extend_from_slice(&2u64.to_le_bytes());
        expected.push(0);
        let table = [
            1, 0, 0, 0, 6, 0, 0, 0, b'p', b'u', b'b', b'l', b'i', b'c', 1, 0, 0, 0, b'l', 3, 0, 0,
            0, // id, schema, name, column count
            1, 0, 0, 0, b'd', 6, 0, // d Date NOT NULL
            1, 0, 0, 0, b'p', 5, 12, 2, 0, // p Decimal(12, 2) NOT NULL
            1, 0, 0, 0, b'n', 0, 0, // n Int64 NOT NULL
            3, 2, 0, 0, 0, 1, 0, // key (n, d, p)
            1, 3, 0, 0, 0, // primary_key_index = Some(IndexId(3))
        ];
        expected.extend_from_slice(&table);
        assert_eq!(encode_record(&catalog), expected);
        assert_eq!(decode_record(&expected), Ok(catalog));
        let key_at = expected.len() - 12;
        for bad in [0u8, 17] {
            let mut bytes = expected[..key_at].to_vec();
            bytes.push(bad);
            bytes.extend(std::iter::repeat_n(0u8, 2 * usize::from(bad)));
            bytes.push(0); // primary_key_index = None
            assert!(
                decode_record(&bytes)
                    .unwrap_err()
                    .to_string()
                    .contains(&format!("primary key of {bad} columns")),
                "{bad}"
            );
        }
    }

    /// A patch (docs/internals/storage-and-wal.md) is mutation tag 2, `base_ts: u64`,
    /// `count: u32`, then per slot `column: u16` and a value. The e-shop's stock decrement (one
    /// `Int64` slot) is a 36-byte mutation. Non-canonical patches are decode errors.
    #[test]
    fn patch_golden_bytes() {
        let stock = RowMutation {
            table: TableId::new(4),
            row_id: RowId::new(9),
            op: MutationOp::Patch {
                base_ts: Timestamp::new(5),
                slots: vec![(ColumnId::new(6), Value::Int64(-1))],
            },
        };
        let record = Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(7),
            txn_id: TxnId::new(8),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![stock],
        });
        let mut head = vec![FORMAT_VERSION, 1, 1];
        for n in [7u64, 8, 1] {
            head.extend_from_slice(&n.to_le_bytes());
        }
        head.extend_from_slice(&1u32.to_le_bytes());
        let mut mutation = Vec::new();
        mutation.extend_from_slice(&4u32.to_le_bytes());
        mutation.extend_from_slice(&9u64.to_le_bytes());
        mutation.push(2);
        mutation.extend_from_slice(&5u64.to_le_bytes());
        mutation.extend_from_slice(&1u32.to_le_bytes());
        mutation.extend_from_slice(&6u16.to_le_bytes());
        mutation.push(2);
        mutation.extend_from_slice(&(-1i64).to_le_bytes());
        assert_eq!(mutation.len(), 36, "exit 5: the stock decrement's mutation");
        let expected = [head.clone(), mutation].concat();
        assert_eq!(encode_record(&record), expected);
        assert_eq!(decode_record(&expected), Ok(record));
        // Non-canonical: no slots, base_ts 0 or not below commit_ts, unsorted or repeated slots.
        let bad = |base_ts: u64, slots: &[(u16, i64)]| {
            let mut b = head.clone();
            b.extend_from_slice(&4u32.to_le_bytes());
            b.extend_from_slice(&9u64.to_le_bytes());
            b.push(2);
            b.extend_from_slice(&base_ts.to_le_bytes());
            b.extend_from_slice(&u32::try_from(slots.len()).unwrap().to_le_bytes());
            for (c, v) in slots {
                b.extend_from_slice(&c.to_le_bytes());
                b.push(2);
                b.extend_from_slice(&v.to_le_bytes());
            }
            decode_record(&b).unwrap_err().to_string()
        };
        assert!(bad(5, &[]).contains("without slots"));
        assert!(bad(0, &[(1, 1)]).contains("base_ts"));
        assert!(bad(7, &[(1, 1)]).contains("base_ts"));
        assert!(bad(9, &[(1, 1)]).contains("base_ts"));
        assert!(bad(5, &[(2, 1), (1, 1)]).contains("strictly ascending"));
        assert!(bad(5, &[(1, 1), (1, 2)]).contains("strictly ascending"));
    }

    /// `AlterTable` change tags 3 (add: table, column as in `put_table_def`, default value),
    /// 4 (rename: table, slot u16, name), 5 (drop: table, slot u16), catalog `kind_version` 1;
    /// an older decoder that knows only tags 0–2 rejects them ("invalid catalog change tag").
    #[test]
    fn alter_table_golden_bytes() {
        let rec = |change| {
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(2),
                catalog_version: CatalogVersion::new(3),
                change: CatalogChange::AlterTable {
                    table: TableId::new(1),
                    change,
                },
            })
        };
        let head = |tag: u8| {
            let mut v = vec![FORMAT_VERSION, 2, 1];
            v.extend_from_slice(&2u64.to_le_bytes());
            v.extend_from_slice(&3u64.to_le_bytes());
            v.push(tag);
            v.extend_from_slice(&1u32.to_le_bytes());
            v
        };
        let add = rec(SchemaChange::AddColumn {
            column: ColumnDef {
                name: "c".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            default: Value::Int64(5),
        });
        let mut expected = head(3);
        expected.extend_from_slice(&[1, 0, 0, 0, b'c', 0, 0, 2]);
        expected.extend_from_slice(&5i64.to_le_bytes());
        assert_eq!(encode_record(&add), expected);
        assert_eq!(decode_record(&expected), Ok(add));
        let rename = rec(SchemaChange::RenameColumn {
            column: ColumnId::new(2),
            name: "d".to_owned(),
        });
        let mut expected = head(4);
        expected.extend_from_slice(&[2, 0, 1, 0, 0, 0, b'd']);
        assert_eq!(encode_record(&rename), expected);
        assert_eq!(decode_record(&expected), Ok(rename));
        let drop = rec(SchemaChange::DropColumn {
            column: ColumnId::new(2),
        });
        let mut expected = head(5);
        expected.extend_from_slice(&[2, 0]);
        assert_eq!(encode_record(&drop), expected);
        assert_eq!(decode_record(&expected), Ok(drop));
        let drop_tbl = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(2),
            catalog_version: CatalogVersion::new(3),
            change: CatalogChange::DropTable {
                table: TableId::new(1),
            },
        });
        assert_eq!(encode_record(&drop_tbl), head(9));
        assert_eq!(decode_record(&head(9)), Ok(drop_tbl));
        let idx_failed = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(2),
            catalog_version: CatalogVersion::new(3),
            change: CatalogChange::IndexFailed {
                index: IndexId::new(1),
                reason: "bad".to_owned(),
            },
        });
        let mut expected = head(10);
        expected.extend_from_slice(&[3, 0, 0, 0, b'b', b'a', b'd']);
        assert_eq!(encode_record(&idx_failed), expected);
        assert_eq!(decode_record(&expected), Ok(idx_failed));
        let mut unknown = head(21);
        unknown.extend_from_slice(&[2, 0]);
        assert!(
            decode_record(&unknown)
                .unwrap_err()
                .to_string()
                .contains("invalid catalog change tag 21")
        );
    }

    /// Golden bytes of a bitmap `CreateIndex` with one position, seven
    /// positions and banded `Decimal`, `Date` and `Timestamp` positions (written by hand), and
    /// the decoder's structural refusals: a count of 0 or 17 and an unknown value tag in a
    /// bound.
    #[test]
    fn phase_24b_bitmap_positions_golden_bytes() {
        use rizzdb_core::{Bands, BitmapColumn};
        let rec = |columns: Vec<BitmapColumn>| {
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(2),
                catalog_version: CatalogVersion::new(3),
                change: CatalogChange::CreateIndex(IndexDef {
                    id: IndexId::new(1),
                    name: "i".to_owned(),
                    table: TableId::new(4),
                    kind: IndexKind::Bitmap { columns },
                }),
            })
        };
        let head = || {
            let mut v = vec![FORMAT_VERSION, 2, 1];
            v.extend_from_slice(&2u64.to_le_bytes());
            v.extend_from_slice(&3u64.to_le_bytes());
            v.push(2); // CreateIndex
            v.extend_from_slice(&1u32.to_le_bytes());
            v.extend_from_slice(&[1, 0, 0, 0, b'i']);
            v.extend_from_slice(&4u32.to_le_bytes());
            v.push(1); // kind: bitmap
            v
        };
        let round_trip = |record: &Record, expected: &[u8]| {
            assert_eq!(encode_record(record), expected);
            assert_eq!(decode_record(expected).as_ref(), Ok(record));
        };
        // One position: count 1, column 0x0102, band_count 0.
        let one = rec(vec![BitmapColumn::plain(ColumnId::new(0x0102))]);
        let mut expected = head();
        expected.extend_from_slice(&[1, 2, 1, 0]);
        round_trip(&one, &expected);
        // Seven positions, the last banded at [1] (Int64 tag 2).
        let mut seven: Vec<BitmapColumn> = (1..=6)
            .map(|c| BitmapColumn::plain(ColumnId::new(c)))
            .collect();
        seven.push(BitmapColumn {
            column: ColumnId::new(8),
            bands: Some(Bands::from_decoded(vec![Value::Int64(1)]).unwrap()),
        });
        let mut expected = head();
        expected.push(7);
        for c in 1..=6u8 {
            expected.extend_from_slice(&[c, 0, 0]);
        }
        expected.extend_from_slice(&[8, 0, 1, 2]);
        expected.extend_from_slice(&1i64.to_le_bytes());
        round_trip(&rec(seven), &expected);
        // Banded Decimal(14, 2) at [10.00, 20.00], Date at [day 3], Timestamp at [-1 µs].
        let money = |units: i64| Value::decimal(i128::from(units), 2).unwrap();
        let banded = rec(vec![
            BitmapColumn {
                column: ColumnId::new(6),
                bands: Some(Bands::from_decoded(vec![money(1_000), money(2_000)]).unwrap()),
            },
            BitmapColumn {
                column: ColumnId::new(9),
                bands: Some(Bands::from_decoded(vec![Value::date_days(3).unwrap()]).unwrap()),
            },
            BitmapColumn {
                column: ColumnId::new(10),
                bands: Some(
                    Bands::from_decoded(vec![Value::timestamp_micros(-1).unwrap()]).unwrap(),
                ),
            },
        ]);
        let mut expected = head();
        expected.extend_from_slice(&[3, 6, 0, 2]);
        for units in [1_000i64, 2_000] {
            expected.extend_from_slice(&[6, 2]); // Decimal tag, scale
            expected.extend_from_slice(&units.to_le_bytes());
        }
        expected.extend_from_slice(&[9, 0, 1, 7]); // Date tag, days
        expected.extend_from_slice(&3u32.to_le_bytes());
        expected.extend_from_slice(&[10, 0, 1, 8]); // Timestamp tag, micros
        expected.extend_from_slice(&(-1i64).to_le_bytes());
        round_trip(&banded, &expected);
        // Structure: 0 or 17 positions, an unknown tag in a bound.
        for n in [0u8, 17] {
            let mut bad = head();
            bad.push(n);
            bad.extend(std::iter::repeat_n([1u8, 0, 0], usize::from(n)).flatten());
            assert!(
                decode_record(&bad)
                    .unwrap_err()
                    .to_string()
                    .contains(&format!("a bitmap index of {n} columns")),
                "{n}"
            );
        }
        let mut bad = head();
        bad.extend_from_slice(&[1, 1, 0, 1, 99]);
        assert!(
            decode_record(&bad).unwrap_err().to_string().contains("99"),
            "an unknown bound tag"
        );
    }

    /// A bitmap position's bounds that are not strictly ascending
    /// values of one variant fail at decode (the WAL reader's `WalCorrupted`), not at the
    /// catalog's check. A count of 0 is an unbanded position and a count is a `u8`, so an empty
    /// or a 256-entry list cannot be encoded (`Bands::from_decoded`'s own tests cover both).
    #[test]
    fn invalid_band_bounds_fail_at_decode() {
        let bytes = |bounds: &[Value]| {
            let mut w = Writer::new();
            w.u8(FORMAT_VERSION); // format
            w.u8(2); // catalog
            w.u8(1); // kind version
            w.u64(2);
            w.u64(3);
            w.u8(2); // CreateIndex
            w.u32(1);
            w.str("i");
            w.u32(4);
            w.u8(1); // kind: bitmap
            w.u8(1); // one position
            w.u16(0);
            w.u8(u8::try_from(bounds.len()).unwrap());
            for b in bounds {
                put_value(&mut w, b);
            }
            w.into_bytes()
        };
        let ints = |b: &[i64]| b.iter().map(|v| Value::Int64(*v)).collect::<Vec<_>>();
        let all: Vec<i64> = (0..255).collect();
        assert!(decode_record(&bytes(&ints(&[1, 2]))).is_ok());
        assert!(decode_record(&bytes(&ints(&all))).is_ok());
        for bad in [
            ints(&[3, 1]),
            ints(&[1, 1]),
            ints(&[1, 5, 5]),
            vec![Value::Int64(1), Value::text("a")],
            vec![Value::Null, Value::Int64(1)],
            vec![Value::Int64(1), Value::date_days(2).unwrap()],
        ] {
            let err = decode_record(&bytes(&bad)).unwrap_err().to_string();
            assert!(err.contains("band bounds of column 0"), "{bad:?}: {err}");
        }
    }

    /// Golden bytes of the index kinds and of the three lifecycle changes (tags 6–8,
    /// `u32` id), and refusal of an unknown index kind.
    #[test]
    fn phase_23_catalog_golden_bytes() {
        let rec = |change: CatalogChange| {
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(2),
                catalog_version: CatalogVersion::new(3),
                change,
            })
        };
        let head = |tag: u8| {
            let mut v = vec![FORMAT_VERSION, 2, 1];
            v.extend_from_slice(&2u64.to_le_bytes());
            v.extend_from_slice(&3u64.to_le_bytes());
            v.push(tag);
            v
        };
        let index = |kind: IndexKind| IndexDef {
            id: IndexId::new(1),
            name: "i".to_owned(),
            table: TableId::new(4),
            kind,
        };
        let def_head = || {
            let mut v = head(2);
            v.extend_from_slice(&1u32.to_le_bytes());
            v.extend_from_slice(&[1, 0, 0, 0, b'i']);
            v.extend_from_slice(&4u32.to_le_bytes());
            v
        };
        let bitmap = rec(CatalogChange::CreateIndex(index(IndexKind::Bitmap {
            columns: vec![rizzdb_core::BitmapColumn::plain(ColumnId::new(5))],
        })));
        // Payload format 5+: count 1, column 5, no bands.
        let mut expected = def_head();
        expected.extend_from_slice(&[1, 1, 5, 0, 0]);
        assert_eq!(encode_record(&bitmap), expected);
        assert_eq!(decode_record(&expected), Ok(bitmap));
        let ordered = rec(CatalogChange::CreateIndex(index(IndexKind::ordered_plain(
            vec![ColumnId::new(2), ColumnId::new(0x0103)],
            vec![false, false],
            true,
        ))));
        let mut expected = def_head();
        expected.extend_from_slice(&[2, 1, 2, 2, 0, 3, 1]);
        assert_eq!(encode_record(&ordered), expected);
        assert_eq!(decode_record(&expected), Ok(ordered));
        let ordered_desc = rec(CatalogChange::CreateIndex(index(IndexKind::ordered_plain(
            vec![ColumnId::new(2), ColumnId::new(0x0103)],
            vec![true, false],
            false,
        ))));
        let mut expected = def_head();
        expected.extend_from_slice(&[4, 0, 1, 0, 2, 2, 0, 3, 1]);
        assert_eq!(encode_record(&ordered_desc), expected);
        assert_eq!(decode_record(&expected), Ok(ordered_desc));
        let fulltext = rec(CatalogChange::CreateIndex(index(IndexKind::Fulltext {
            columns: vec![ColumnId::new(2), ColumnId::new(0x0103)],
        })));
        let mut expected = def_head();
        expected.extend_from_slice(&[3, 2, 2, 0, 3, 1]);
        assert_eq!(encode_record(&fulltext), expected);
        assert_eq!(decode_record(&expected), Ok(fulltext));
        let json_bm = rec(CatalogChange::CreateIndex(index(IndexKind::JsonBitmap {
            column: ColumnId::new(0x0104),
        })));
        let mut expected = def_head();
        expected.extend_from_slice(&[5, 4, 1]);
        assert_eq!(encode_record(&json_bm), expected);
        assert_eq!(decode_record(&expected), Ok(json_bm));
        let mut bad_kind = def_head();
        bad_kind.extend_from_slice(&[7, 0]);
        assert!(
            decode_record(&bad_kind)
                .unwrap_err()
                .to_string()
                .contains("invalid index kind 7")
        );
        for (tag, change) in [
            (
                6,
                CatalogChange::DropIndex {
                    index: IndexId::new(0x0102),
                },
            ),
            (
                8,
                CatalogChange::IndexReady {
                    index: IndexId::new(0x0102),
                },
            ),
        ] {
            let record = rec(change);
            let mut expected = head(tag);
            expected.extend_from_slice(&0x0102u32.to_le_bytes());
            assert_eq!(encode_record(&record), expected);
            assert_eq!(decode_record(&expected), Ok(record));
        }
        let failed = rec(CatalogChange::IndexFailed {
            index: IndexId::new(0x0102),
            reason: "bad crc".to_owned(),
        });
        let mut expected_failed = head(10);
        expected_failed.extend_from_slice(&0x0102u32.to_le_bytes());
        expected_failed.extend_from_slice(&7u32.to_le_bytes());
        expected_failed.extend_from_slice(b"bad crc");
        assert_eq!(encode_record(&failed), expected_failed);
        assert_eq!(decode_record(&expected_failed), Ok(failed));
        // Tags 1 and 7 (removed column projection create/drop, ADR-0035) are invalid in
        // payload format 6 (the WAL's corruption error).
        for tag in [1u8, 7] {
            let mut bytes = head(tag);
            bytes.extend_from_slice(&0x0102u32.to_le_bytes());
            assert_eq!(
                decode_record(&bytes).unwrap_err().to_string(),
                format!("invalid catalog change tag {tag} (removed column projection, ADR-0035)")
            );
        }
    }

    /// The payload's format byte is checked first (any value but 6 is an error the
    /// WAL reader never lets through), then the record kind's `kind_version`.
    #[test]
    fn format_byte_and_kind_version() {
        let commit = Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(7),
            txn_id: TxnId::new(8),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![],
        });
        let mut v2 = encode_record(&commit);
        assert_eq!(v2[..3], [FORMAT_VERSION, KIND_COMMIT, KIND_VERSION]);
        for other in [0u8, 1, 2, 3, 4, 5, 6, 7, 8, FORMAT_VERSION + 1, 255] {
            let mut bytes = v2.clone();
            bytes[0] = other;
            assert_eq!(
                decode_record(&bytes).unwrap_err().to_string(),
                format!("unknown format version {other}")
            );
        }
        v2[2] = KIND_VERSION + 1;
        assert!(
            decode_record(&v2)
                .unwrap_err()
                .to_string()
                .contains("unknown version 2 of record kind 1")
        );
    }

    /// Storage kind in the catalog: an LSM table's `CreateTable` is written with catalog
    /// `kind_version` 2 and its storage byte and round-trips; a reference table's stays
    /// version 1 and byte-identical; a version 1 record decodes as the reference authority; a
    /// version 2 record with a reference byte is accepted, an unknown byte rejected, and
    /// version 2 of a commit record stays unknown. A column-primary table (byte 3) also
    /// round-trips.
    #[test]
    fn create_table_records_the_storage_kind() {
        let def = |storage| TableDef {
            id: TableId::new(4),
            name: rizzdb_core::ObjectName::in_public("t"),
            columns: vec![ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            }],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(IndexId::ZERO),
            storage,
            evolution: Default::default(),
            constraints: Default::default(),
        };
        let rec = |storage| {
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(1),
                catalog_version: CatalogVersion::new(1),
                change: CatalogChange::CreateTable(def(storage)),
            })
        };
        let reference = encode_record(&rec(TableStorage::Reference));
        assert_eq!(reference[2], KIND_VERSION);
        let lsm = encode_record(&rec(TableStorage::Lsm));
        assert_eq!(lsm[2], CATALOG_KIND_VERSION_2);
        assert_eq!(lsm.len(), reference.len() + 1);
        assert_eq!(*lsm.last().unwrap(), 2);
        assert_eq!(&lsm[3..lsm.len() - 1], &reference[3..]);
        assert_eq!(decode_record(&lsm), Ok(rec(TableStorage::Lsm)));
        assert_eq!(decode_record(&reference), Ok(rec(TableStorage::Reference)));
        let mut explicit = lsm.clone();
        *explicit.last_mut().unwrap() = 1;
        assert_eq!(decode_record(&explicit), Ok(rec(TableStorage::Reference)));
        // Tag 3 is a column-primary table and round-trips; 4 is unknown.
        let column = encode_record(&rec(TableStorage::Column));
        assert_eq!(column[2], CATALOG_KIND_VERSION_2);
        assert_eq!(*column.last().unwrap(), 3);
        assert_eq!(decode_record(&column), Ok(rec(TableStorage::Column)));
        *explicit.last_mut().unwrap() = 4;
        assert!(
            decode_record(&explicit)
                .unwrap_err()
                .to_string()
                .contains("invalid storage kind 4")
        );
        let mut truncated = lsm.clone();
        truncated.pop();
        assert!(decode_record(&truncated).is_err());
        let mut commit = encode_record(&Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(7),
            txn_id: TxnId::new(8),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![],
        }));
        commit[2] = CATALOG_KIND_VERSION_2;
        assert!(decode_record(&commit).is_err());
    }

    #[test]
    fn rejects_non_canonical_nan() {
        let mut w = Writer::new();
        w.u8(3);
        w.u64(0x7ff8_0000_0000_0001);
        assert_eq!(
            get_value(&mut Reader::new(&w.into_bytes())),
            Err(CodecError::NonCanonicalFloat)
        );
    }

    #[test]
    fn catalog_version_3_constraints_round_trip() {
        let mut constraints = TableConstraints::default();
        constraints.default_exprs.insert(
            ColumnId::new(1),
            rizzdb_core::CatalogExpr::Func {
                op: rizzdb_core::BuiltinScalarOp::CurrentTimestamp,
                args: Vec::new(),
                result_type: Some(DataType::Timestamptz),
            },
        );
        constraints.checks.push(CheckConstraint::new(
            Some("ck_pos".to_owned()),
            rizzdb_core::CatalogExpr::Cmp {
                op: rizzdb_core::ast::CmpOp::Gt,
                lhs: Box::new(rizzdb_core::CatalogExpr::Column(ColumnId::ZERO)),
                rhs: Box::new(rizzdb_core::CatalogExpr::Literal(Value::Int64(0))),
            },
        ));
        constraints.checks.push(CheckConstraint::new(
            None,
            rizzdb_core::CatalogExpr::Cmp {
                op: rizzdb_core::ast::CmpOp::Ge,
                lhs: Box::new(rizzdb_core::CatalogExpr::Column(ColumnId::new(2))),
                rhs: Box::new(rizzdb_core::CatalogExpr::Literal(Value::Int64(0))),
            },
        ));
        let def = TableDef {
            id: TableId::new(0),
            name: rizzdb_core::ObjectName::in_public("events"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "ts".to_owned(),
                    data_type: DataType::Timestamp,
                    nullable: false,
                },
                ColumnDef {
                    name: "val".to_owned(),
                    data_type: DataType::Int64,
                    nullable: true,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(IndexId::ZERO),
            storage: TableStorage::Lsm,
            evolution: Default::default(),
            constraints,
        };
        let rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(1),
            catalog_version: CatalogVersion::new(1),
            change: CatalogChange::CreateTable(def),
        });
        let bytes = encode_record(&rec);
        assert_eq!(bytes[2], CATALOG_KIND_VERSION_3);
        assert_eq!(decode_record(&bytes).unwrap(), rec);
        // Truncated v3 record fails cleanly.
        let mut truncated = bytes.clone();
        truncated.pop();
        assert!(decode_record(&truncated).is_err());
    }

    #[test]
    fn catalog_version_4_foreign_keys_round_trip() {
        let mut constraints = TableConstraints::default();
        constraints
            .foreign_keys
            .push(rizzdb_core::ForeignKeyConstraint {
                name: Some("orders_user_fkey".to_owned()),
                columns: vec![ColumnId::new(1)],
                parent_table: TableId::new(0),
                parent_columns: vec![ColumnId::ZERO],
                on_delete: rizzdb_core::ForeignKeyAction::Cascade,
                on_update: rizzdb_core::ForeignKeyAction::SetNull,
                validated: true,
            });
        constraints
            .foreign_keys
            .push(rizzdb_core::ForeignKeyConstraint {
                name: None,
                columns: vec![ColumnId::new(1), ColumnId::new(2)],
                parent_table: TableId::new(7),
                parent_columns: vec![ColumnId::ZERO, ColumnId::new(1)],
                on_delete: rizzdb_core::ForeignKeyAction::Restrict,
                on_update: rizzdb_core::ForeignKeyAction::Restrict,
                validated: true,
            });
        let def = TableDef {
            id: TableId::new(1),
            name: rizzdb_core::ObjectName::in_public("orders"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "user_id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: true,
                },
                ColumnDef {
                    name: "org_id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: true,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(IndexId::ZERO),
            storage: TableStorage::Lsm,
            evolution: Default::default(),
            constraints,
        };
        let rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(2),
            catalog_version: CatalogVersion::new(2),
            change: CatalogChange::CreateTable(def),
        });
        let bytes = encode_record(&rec);
        assert_eq!(bytes[2], CATALOG_KIND_VERSION_4);
        assert_eq!(decode_record(&bytes).unwrap(), rec);
        let mut truncated = bytes.clone();
        truncated.pop();
        assert!(decode_record(&truncated).is_err());
    }

    #[test]
    fn catalog_v5_keyless_table_round_trip() {
        let mut constraints = rizzdb_core::TableConstraints::default();
        constraints.default_exprs.insert(
            ColumnId::new(1),
            rizzdb_core::CatalogExpr::Literal(Value::text("x")),
        );
        let def = TableDef {
            id: TableId::new(3),
            name: rizzdb_core::ObjectName::in_public("events"),
            columns: vec![
                ColumnDef {
                    name: "ts".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "tag".to_owned(),
                    data_type: DataType::Text,
                    nullable: true,
                },
            ],
            primary_key: Vec::new(),
            primary_key_index: None,
            storage: TableStorage::Column,
            evolution: Default::default(),
            constraints,
        };
        let rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(4),
            catalog_version: CatalogVersion::new(4),
            change: CatalogChange::CreateTable(def),
        });
        let bytes = encode_record(&rec);
        assert_eq!(bytes[2], CATALOG_KIND_VERSION_5);
        assert_eq!(decode_record(&bytes).unwrap(), rec);
        // Keyless table under an older catalog version byte is refused.
        let mut downgraded = bytes.clone();
        downgraded[2] = CATALOG_KIND_VERSION_4;
        assert!(decode_record(&downgraded).is_err());
        let mut truncated = bytes;
        truncated.pop();
        assert!(decode_record(&truncated).is_err());
    }

    #[test]
    fn catalog_v6_create_table_with_indexes_round_trip() {
        let mut constraints = rizzdb_core::TableConstraints::default();
        constraints.default_exprs.insert(
            ColumnId::new(1),
            rizzdb_core::CatalogExpr::Literal(Value::text("u")),
        );
        constraints.checks.push(CheckConstraint::new(
            Some("c_pos".to_owned()),
            rizzdb_core::CatalogExpr::Cmp {
                op: rizzdb_core::ast::CmpOp::Gt,
                lhs: Box::new(rizzdb_core::CatalogExpr::Column(ColumnId::ZERO)),
                rhs: Box::new(rizzdb_core::CatalogExpr::Literal(Value::Int64(0))),
            },
        ));
        constraints
            .foreign_keys
            .push(rizzdb_core::ForeignKeyConstraint {
                name: Some("fk_parent".to_owned()),
                columns: vec![ColumnId::new(0)],
                parent_table: TableId::new(1),
                parent_columns: vec![ColumnId::new(0)],
                on_delete: rizzdb_core::ForeignKeyAction::Restrict,
                on_update: rizzdb_core::ForeignKeyAction::Cascade,
                validated: true,
            });
        let table = TableDef {
            id: TableId::new(2),
            name: rizzdb_core::ObjectName::in_public("users"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "email".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "handle".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
            primary_key_index: Some(IndexId::new(0)),
            storage: TableStorage::Column,
            evolution: Default::default(),
            constraints,
        };
        let indexes = vec![
            IndexDef {
                id: IndexId::new(0),
                name: "users_email_key".to_owned(),
                table: TableId::new(2),
                kind: IndexKind::ordered_plain(vec![ColumnId::new(1)], vec![false], true),
            },
            IndexDef {
                id: IndexId::new(1),
                name: "users_handle_key".to_owned(),
                table: TableId::new(2),
                kind: IndexKind::ordered_plain(vec![ColumnId::new(2)], vec![false], true),
            },
        ];
        let rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(7),
            catalog_version: CatalogVersion::new(5),
            change: CatalogChange::CreateTableWithIndexes {
                table: table.clone(),
                indexes: indexes.clone(),
            },
        });
        let bytes = encode_record(&rec);
        assert_eq!(bytes[2], CATALOG_KIND_VERSION_6);
        assert_eq!(decode_record(&bytes).unwrap(), rec);

        // Keyless table with unique index also round-trips cleanly under v6.
        let mut keyless_table = table;
        keyless_table.primary_key.clear();
        keyless_table.primary_key_index = None;
        let keyless_rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(8),
            catalog_version: CatalogVersion::new(6),
            change: CatalogChange::CreateTableWithIndexes {
                table: keyless_table.clone(),
                indexes: vec![indexes[0].clone()],
            },
        });
        let keyless_bytes = encode_record(&keyless_rec);
        assert_eq!(keyless_bytes[2], CATALOG_KIND_VERSION_6);
        assert_eq!(decode_record(&keyless_bytes).unwrap(), keyless_rec);

        // Empty index list under tag 11 is rejected cleanly.
        let empty_rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(9),
            catalog_version: CatalogVersion::new(7),
            change: CatalogChange::CreateTableWithIndexes {
                table: keyless_table,
                indexes: Vec::new(),
            },
        });
        let empty_bytes = encode_record(&empty_rec);
        assert!(decode_record(&empty_bytes).is_err());

        // Older catalog version byte is rejected.
        let mut downgraded = bytes.clone();
        downgraded[2] = CATALOG_KIND_VERSION_5;
        assert!(decode_record(&downgraded).is_err());

        // Truncated payload is rejected cleanly.
        let mut truncated = bytes;
        truncated.pop();
        assert!(decode_record(&truncated).is_err());
    }

    #[test]
    fn catalog_batch_v7_codec_and_rejects_malformed() {
        let new_table = TableDef {
            id: TableId::new(1),
            name: rizzdb_core::ObjectName::in_public("items"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "code".to_owned(),
                    data_type: DataType::Text,
                    nullable: true,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
            primary_key_index: Some(IndexId::new(0)),
            storage: TableStorage::Column,
            evolution: Default::default(),
            constraints: Default::default(),
        };
        let new_idx = IndexDef {
            id: IndexId::new(1),
            name: "items_code_key".to_owned(),
            table: TableId::new(1),
            kind: IndexKind::ordered_plain(vec![ColumnId::new(1)], vec![false], true),
        };
        let rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(5),
            catalog_version: CatalogVersion::new(3),
            change: CatalogChange::Batch(vec![
                CatalogChange::DropIndex {
                    index: IndexId::new(0),
                },
                CatalogChange::DropTable {
                    table: TableId::new(0),
                },
                CatalogChange::CreateTable(new_table),
                CatalogChange::CreateIndex(new_idx),
                CatalogChange::IndexReady {
                    index: IndexId::new(1),
                },
            ]),
        });
        let bytes = encode_record(&rec);
        assert_eq!(bytes[2], CATALOG_KIND_VERSION_7);
        assert_eq!(decode_record(&bytes).unwrap(), rec);

        // Downgraded catalog version byte is rejected.
        let mut downgraded = bytes.clone();
        downgraded[2] = CATALOG_KIND_VERSION_6;
        assert!(decode_record(&downgraded).is_err());

        // Empty batch is rejected.
        let empty = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(6),
            catalog_version: CatalogVersion::new(4),
            change: CatalogChange::Batch(Vec::new()),
        });
        assert!(decode_record(&encode_record(&empty)).is_err());

        // Nested batch (tag 12 inside tag 12) is rejected on decode.
        let mut nested = Writer::new();
        nested.u8(FORMAT_VERSION);
        nested.u8(KIND_CATALOG);
        nested.u8(CATALOG_KIND_VERSION_7);
        nested.u64(6);
        nested.u64(4);
        nested.u8(12); // outer Batch
        nested.len(1);
        nested.u8(12); // nested Batch
        nested.len(1);
        nested.u8(9); // DropTable
        nested.u32(0);
        assert!(decode_record(&nested.into_bytes()).is_err());

        // Truncated payload is rejected cleanly.
        let mut truncated = bytes;
        truncated.pop();
        assert!(decode_record(&truncated).is_err());
    }

    #[test]
    fn decimal_value_tag_6_and_10_canonical_codec() {
        let narrow = Value::decimal(123_456_789_012_345_678, 4).unwrap();
        let wide = Value::decimal(1_234_567_890_123_456_789_012_345, 5).unwrap();
        let max_units = 10i128.pow(38) - 1;
        let wide_max = Value::decimal(max_units, 10).unwrap();
        let wide_min = Value::decimal(-max_units, 10).unwrap();

        let mut w = Writer::new();
        put_value(&mut w, &narrow);
        let narrow_bytes = w.into_bytes();
        assert_eq!(narrow_bytes[0], 6);
        assert_eq!(narrow_bytes.len(), value_len(&narrow));
        let mut r = Reader::new(&narrow_bytes);
        assert_eq!(get_value(&mut r).unwrap(), narrow);
        let mut r_skip = Reader::new(&narrow_bytes);
        skip_value(&mut r_skip).unwrap();
        assert!(r_skip.finish().is_ok());

        for v in [&wide, &wide_max, &wide_min] {
            let mut w = Writer::new();
            put_value(&mut w, v);
            let bytes = w.into_bytes();
            assert_eq!(bytes[0], 10);
            assert_eq!(bytes.len(), 18);
            assert_eq!(bytes.len(), value_len(v));
            let mut r = Reader::new(&bytes);
            assert_eq!(get_value(&mut r).unwrap(), *v);
            assert!(r.finish().is_ok());
            let mut r_skip = Reader::new(&bytes);
            skip_value(&mut r_skip).unwrap();
            assert!(r_skip.finish().is_ok());
        }

        // Non-canonical tag 10 carrying i64-fitting units must be rejected by both get_value
        // and skip_value to preserve the canonical 1-to-1 bijection.
        let mut bad = Writer::new();
        bad.u8(10);
        bad.u8(2);
        bad.i128(12_345);
        let bad_bytes = bad.into_bytes();
        assert!(get_value(&mut Reader::new(&bad_bytes)).is_err());
        assert!(skip_value(&mut Reader::new(&bad_bytes)).is_err());
    }

    #[test]
    fn time_and_interval_value_and_row_codec_roundtrip() {
        let t0 = Value::Time(rizzdb_core::TimeMicros::parse("14:30:45.123456").unwrap());
        let t24 = Value::Time(rizzdb_core::TimeMicros::parse("24:00:00").unwrap());
        let iv = Value::Interval(rizzdb_core::Interval::new(14, -3, 1_234_567));
        for (v, expected_tag, expected_len) in [(&t0, 21u8, 9usize), (&t24, 21, 9), (&iv, 22, 17)] {
            let mut w = Writer::new();
            put_value(&mut w, v);
            let bytes = w.into_bytes();
            assert_eq!(bytes[0], expected_tag);
            assert_eq!(bytes.len(), expected_len);
            assert_eq!(bytes.len(), value_len(v));
            let mut r = Reader::new(&bytes);
            assert_eq!(get_value(&mut r).unwrap(), *v);
            assert!(r.finish().is_ok());
            let mut r_skip = Reader::new(&bytes);
            skip_value(&mut r_skip).unwrap();
            assert!(r_skip.finish().is_ok());
        }
        // Row roundtrip + skip_row + check_row covering tags 21 & 22 alongside other types.
        let row = Row::new(vec![Value::Int64(7), t0, iv, Value::Null]);
        let mut w = Writer::new();
        put_row(&mut w, &row);
        let row_bytes = w.into_bytes();
        assert_eq!(row_bytes.len(), row_len(&row));
        let mut r = Reader::new(&row_bytes);
        assert_eq!(get_row(&mut r).unwrap(), row);
        assert!(r.finish().is_ok());
        let mut r_skip = Reader::new(&row_bytes);
        let (cols, _) = skip_row(&mut r_skip).unwrap();
        assert_eq!(cols, 4);
        assert!(r_skip.finish().is_ok());
        let mut r_chk = Reader::new(&row_bytes);
        check_row(&mut r_chk).unwrap();
        assert!(r_chk.finish().is_ok());
    }

    #[test]
    fn catalog_v8_type_bounds_and_add_column_bounded_roundtrip() {
        use rizzdb_core::{ColumnTypeBound, TableConstraints};
        use std::collections::BTreeMap;

        let mut type_bounds = BTreeMap::new();
        type_bounds.insert(ColumnId::new(2), ColumnTypeBound::Varchar(16));
        type_bounds.insert(ColumnId::new(3), ColumnTypeBound::Char(4));

        let table = TableDef {
            id: TableId::new(5),
            name: rizzdb_core::ObjectName::in_public("bounded"),
            columns: vec![
                ColumnDef {
                    name: "s".to_owned(),
                    data_type: DataType::Int16,
                    nullable: false,
                },
                ColumnDef {
                    name: "i".to_owned(),
                    data_type: DataType::Int32,
                    nullable: true,
                },
                ColumnDef {
                    name: "vc".to_owned(),
                    data_type: DataType::Text,
                    nullable: true,
                },
                ColumnDef {
                    name: "ch".to_owned(),
                    data_type: DataType::Text,
                    nullable: true,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
            primary_key_index: Some(IndexId::new(0)),
            storage: TableStorage::Lsm,
            evolution: Default::default(),
            constraints: TableConstraints {
                type_bounds,
                ..TableConstraints::default()
            },
        };

        // CreateTable with type_bounds emits CATALOG_KIND_VERSION_8 and round-trips.
        let rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(10),
            catalog_version: CatalogVersion::new(2),
            change: CatalogChange::CreateTable(table.clone()),
        });
        let bytes = encode_record(&rec);
        assert_eq!(bytes[2], CATALOG_KIND_VERSION_8);
        assert_eq!(decode_record(&bytes), Ok(rec));

        // CreateTable without type_bounds stays below v8 for backward compatibility.
        let mut plain_table = table.clone();
        plain_table.constraints.type_bounds.clear();
        let plain_rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(11),
            catalog_version: CatalogVersion::new(3),
            change: CatalogChange::CreateTable(plain_table),
        });
        let plain_bytes = encode_record(&plain_rec);
        assert!(plain_bytes[2] < CATALOG_KIND_VERSION_8);
        assert_eq!(decode_record(&plain_bytes), Ok(plain_rec));

        // CreateTableWithIndexes + Batch carrying type_bounds also round-trip on v8.
        let batch_rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(12),
            catalog_version: CatalogVersion::new(4),
            change: CatalogChange::Batch(vec![
                CatalogChange::CreateTableWithIndexes {
                    table: table.clone(),
                    indexes: vec![IndexDef {
                        id: IndexId::new(1),
                        name: "idx_bounded_i".to_owned(),
                        table: TableId::new(5),
                        kind: IndexKind::ordered_plain(vec![ColumnId::new(1)], vec![false], true),
                    }],
                },
                CatalogChange::AlterTable {
                    table: TableId::new(5),
                    change: SchemaChange::AddColumnBounded {
                        column: ColumnDef {
                            name: "extra".to_owned(),
                            data_type: DataType::Text,
                            nullable: true,
                        },
                        default: Value::text("ok"),
                        type_bound: ColumnTypeBound::Char(2),
                    },
                },
            ]),
        });
        let batch_bytes = encode_record(&batch_rec);
        assert_eq!(batch_bytes[2], CATALOG_KIND_VERSION_8);
        assert_eq!(decode_record(&batch_bytes), Ok(batch_rec));

        // Standalone AlterTable(AddColumnBounded) emits v8 and rejects truncated payloads.
        let alter_rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(13),
            catalog_version: CatalogVersion::new(5),
            change: CatalogChange::AlterTable {
                table: TableId::new(5),
                change: SchemaChange::AddColumnBounded {
                    column: ColumnDef {
                        name: "code".to_owned(),
                        data_type: DataType::Text,
                        nullable: true,
                    },
                    default: Value::text("ok"),
                    type_bound: ColumnTypeBound::Varchar(8),
                },
            },
        });
        let alter_bytes = encode_record(&alter_rec);
        assert_eq!(alter_bytes[2], CATALOG_KIND_VERSION_8);
        assert_eq!(decode_record(&alter_bytes), Ok(alter_rec));

        let mut truncated = alter_bytes;
        truncated.pop();
        assert!(decode_record(&truncated).is_err());
    }

    #[test]
    fn catalog_v9_views_round_trip_and_version_gate() {
        let create_rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(20),
            catalog_version: CatalogVersion::new(7),
            change: CatalogChange::CreateView(rizzdb_core::ViewDef {
                name: rizzdb_core::ObjectName::in_public("v_sales"),
                sql: "SELECT id, amount FROM orders".to_owned(),
                columns: vec![
                    ("id".to_owned(), DataType::Int64),
                    (
                        "amount".to_owned(),
                        DataType::Decimal {
                            precision: 10,
                            scale: 2,
                        },
                    ),
                ],
                deps: Vec::new(),
            }),
        });
        let create_bytes = encode_record(&create_rec);
        assert_eq!(create_bytes[2], CATALOG_KIND_VERSION_9);
        assert_eq!(decode_record(&create_bytes), Ok(create_rec.clone()));

        let mut downgraded = create_bytes.clone();
        downgraded[2] = CATALOG_KIND_VERSION_8;
        assert!(decode_record(&downgraded).is_err());

        let drop_rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(21),
            catalog_version: CatalogVersion::new(8),
            change: CatalogChange::DropView {
                name: rizzdb_core::ObjectName::in_public("v_sales"),
            },
        });
        let drop_bytes = encode_record(&drop_rec);
        assert_eq!(drop_bytes[2], CATALOG_KIND_VERSION_9);
        assert_eq!(decode_record(&drop_bytes), Ok(drop_rec));

        let batch_rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(22),
            catalog_version: CatalogVersion::new(9),
            change: CatalogChange::Batch(vec![
                CatalogChange::CreateView(rizzdb_core::ViewDef {
                    name: rizzdb_core::ObjectName::in_public("v_b"),
                    sql: "SELECT 1 AS x".to_owned(),
                    columns: vec![("x".to_owned(), DataType::Int64)],
                    deps: Vec::new(),
                }),
                CatalogChange::DropView {
                    name: rizzdb_core::ObjectName::in_public("v_b"),
                },
            ]),
        });
        let batch_bytes = encode_record(&batch_rec);
        assert_eq!(batch_bytes[2], CATALOG_KIND_VERSION_9);
        assert_eq!(decode_record(&batch_bytes), Ok(batch_rec));
    }

    #[test]
    fn catalog_v10_schema_and_sequence_roundtrip_and_version_gate() {
        let seq = rizzdb_core::SequenceDef {
            id: rizzdb_core::SequenceId::new(1),
            name: rizzdb_core::ObjectName::new("app", "orders_id_seq"),
            data_type: DataType::Int64,
            increment: 2,
            min_value: 1,
            max_value: 1_000_000,
            start_value: 10,
            cache: 1,
            cycle: true,
            last_value: 14,
            is_called: true,
            owned_by: Some((
                rizzdb_core::ObjectName::new("app", "orders"),
                "id".to_owned(),
            )),
            owned_by_id: None,
            identity: Some(rizzdb_core::IdentityKind::Always),
        };
        let cases = vec![
            CatalogChange::CreateSchema {
                name: "app".to_owned(),
            },
            CatalogChange::DropSchema {
                name: "app".to_owned(),
            },
            CatalogChange::CreateSequence(seq.clone()),
            CatalogChange::AlterSequence(seq.clone()),
            CatalogChange::DropSequence {
                id: rizzdb_core::SequenceId::new(1),
                name: rizzdb_core::ObjectName::new("app", "orders_id_seq"),
            },
            CatalogChange::Batch(vec![
                CatalogChange::CreateSchema {
                    name: "app".to_owned(),
                },
                CatalogChange::CreateSequence(seq),
            ]),
        ];
        for (i, change) in cases.into_iter().enumerate() {
            let rec = Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(30 + i as u64),
                catalog_version: CatalogVersion::new(10 + i as u64),
                change,
            });
            let bytes = encode_record(&rec);
            assert_eq!(bytes[2], CATALOG_KIND_VERSION_10);
            assert_eq!(decode_record(&bytes), Ok(rec));
            let mut downgraded = bytes.clone();
            downgraded[2] = CATALOG_KIND_VERSION_9;
            assert!(
                decode_record(&downgraded).is_err(),
                "downgraded v10 record must fail under v9"
            );
        }
    }

    #[test]
    fn catalog_v11_deps_and_cascade_roundtrip_and_version_gate() {
        let view = rizzdb_core::ViewDef {
            name: rizzdb_core::ObjectName::in_public("v_deps"),
            sql: "SELECT \"t\".\"a\", nextval('s_id') FROM t".to_owned(),
            columns: vec![
                ("a".to_owned(), DataType::Int64),
                ("n".to_owned(), DataType::Int64),
            ],
            deps: vec![
                rizzdb_core::ViewDep::Table {
                    table_id: TableId::new(7),
                    column_id: Some(ColumnId::new(0)),
                },
                rizzdb_core::ViewDep::Table {
                    table_id: TableId::new(7),
                    column_id: None,
                },
                rizzdb_core::ViewDep::View {
                    name: rizzdb_core::ObjectName::in_public("v_base"),
                },
                rizzdb_core::ViewDep::Sequence {
                    id: rizzdb_core::SequenceId::new(3),
                },
            ],
        };
        let seq = rizzdb_core::SequenceDef {
            id: rizzdb_core::SequenceId::new(3),
            name: rizzdb_core::ObjectName::new("app", "orders_id_seq"),
            data_type: DataType::Int64,
            increment: 1,
            min_value: 1,
            max_value: i64::MAX,
            start_value: 1,
            cache: 1,
            cycle: false,
            last_value: 1,
            is_called: false,
            owned_by: Some((
                rizzdb_core::ObjectName::new("app", "orders"),
                "id".to_owned(),
            )),
            owned_by_id: Some((TableId::new(11), ColumnId::new(0))),
            identity: None,
        };
        let cases = vec![
            CatalogChange::CreateView(view),
            CatalogChange::CreateSequence(seq.clone()),
            CatalogChange::AlterSequence(seq),
            CatalogChange::AlterTable {
                table: TableId::new(12),
                change: rizzdb_core::SchemaChange::DropForeignKeysReferencing {
                    parent_table: TableId::new(11),
                },
            },
            CatalogChange::AlterTable {
                table: TableId::new(12),
                change: rizzdb_core::SchemaChange::DropColumnDefault {
                    column: ColumnId::new(1),
                },
            },
        ];
        for (i, change) in cases.into_iter().enumerate() {
            let rec = Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(50 + i as u64),
                catalog_version: CatalogVersion::new(20 + i as u64),
                change,
            });
            let bytes = encode_record(&rec);
            assert_eq!(bytes[2], CATALOG_KIND_VERSION_11);
            assert_eq!(decode_record(&bytes), Ok(rec));
            let mut downgraded = bytes.clone();
            downgraded[2] = CATALOG_KIND_VERSION_10;
            assert!(
                decode_record(&downgraded).is_err(),
                "downgraded v11 record must fail under v10"
            );
        }
    }

    #[test]
    fn append_walked_row_slots_rejects_physical_and_logical_type_mismatches() {
        let cases: &[(&str, Value, DataType)] = &[
            ("text into int64", Value::text("oops"), DataType::Int64),
            ("int64 into text", Value::Int64(42), DataType::Text),
            ("int64 into date", Value::Int64(42), DataType::Date),
            (
                "int64 into timestamp",
                Value::Int64(42),
                DataType::Timestamp,
            ),
            (
                "wrong decimal scale",
                Value::Decimal(rizzdb_core::Decimal::new(123, 3).expect("valid decimal")),
                DataType::Decimal {
                    precision: 10,
                    scale: 2,
                },
            ),
            (
                "bytes into text",
                Value::Bytes(vec![1, 2, 3].into()),
                DataType::Text,
            ),
            ("bool into float64", Value::Bool(true), DataType::Float64),
        ];
        for (label, val, expected) in cases {
            let mut w = Writer::new();
            put_row(&mut w, &Row::new(vec![val.clone()]));
            let bytes = w.into_bytes();
            let mut r = Reader::new(&bytes);
            let mut cols = vec![Column::empty(*expected)];
            let mut missing = Vec::new();
            let res = append_walked_row_slots(&mut r, &[(0, 0)], &mut cols, &mut missing);
            assert!(
                res.is_err(),
                "{label}: expected decode error for mismatched slot type, got Ok"
            );
        }
    }

    #[test]
    fn eval_walked_row_filters_rejects_physical_and_logical_type_mismatches() {
        use std::ops::Bound;

        let cases: &[(&str, Value, DataType, Value)] = &[
            (
                "int64 into text",
                Value::Int64(42),
                DataType::Text,
                Value::text("a"),
            ),
            (
                "int64 into date",
                Value::Int64(42),
                DataType::Date,
                Value::date_ymd(2025, 1, 1).expect("date"),
            ),
            (
                "int64 into timestamp",
                Value::Int64(42),
                DataType::Timestamp,
                Value::timestamp_micros(0).expect("ts"),
            ),
            (
                "int64 into decimal",
                Value::Int64(42),
                DataType::Decimal {
                    precision: 10,
                    scale: 2,
                },
                Value::Decimal(rizzdb_core::Decimal::new(100, 2).expect("dec")),
            ),
            (
                "bool into int64",
                Value::Bool(true),
                DataType::Int64,
                Value::Int64(1),
            ),
            (
                "float64 into text",
                Value::float(1.5),
                DataType::Text,
                Value::text("a"),
            ),
            (
                "text into int64",
                Value::text("oops"),
                DataType::Int64,
                Value::Int64(1),
            ),
            (
                "wrong decimal scale",
                Value::Decimal(rizzdb_core::Decimal::new(123, 3).expect("dec")),
                DataType::Decimal {
                    precision: 10,
                    scale: 2,
                },
                Value::Decimal(rizzdb_core::Decimal::new(100, 2).expect("dec")),
            ),
        ];
        for (label, val, expected, bound_val) in cases {
            let mut w = Writer::new();
            put_row(&mut w, &Row::new(vec![val.clone()]));
            let bytes = w.into_bytes();
            let mut r = Reader::new(&bytes);
            let range = rizzdb_core::ValueRange {
                column: rizzdb_core::ColumnId::ZERO,
                lower: Bound::Included(bound_val.clone()),
                upper: Bound::Unbounded,
            };
            let filters = [(
                0usize,
                RowSlotFilter::Range(&range, *expected),
                false,
                &Value::Null,
            )];
            let mut evals = 0u64;
            let res = eval_walked_row_filters(&mut r, &filters, &mut evals);
            assert!(
                res.is_err(),
                "{label}: expected decode error in eval_walked_row_filters, got {res:?}"
            );
        }

        // TextFilter on a non-Text Int64 slot must also return Err instead of false/panic.
        let mut w = Writer::new();
        put_row(&mut w, &Row::new(vec![Value::Int64(7)]));
        let bytes = w.into_bytes();
        let mut r = Reader::new(&bytes);
        let tf = rizzdb_core::TextFilter::like(rizzdb_core::ColumnId::ZERO, "%a%", false);
        let filters = [(0usize, RowSlotFilter::Text(&tf), false, &Value::Null)];
        let mut evals = 0u64;
        assert!(eval_walked_row_filters(&mut r, &filters, &mut evals).is_err());
    }

    #[test]
    fn catalog_v12_alter_table_and_unvalidated_roundtrip() {
        let ck_id_pos = rizzdb_core::CatalogExpr::Cmp {
            op: rizzdb_core::ast::CmpOp::Gt,
            lhs: Box::new(rizzdb_core::CatalogExpr::Column(ColumnId::ZERO)),
            rhs: Box::new(rizzdb_core::CatalogExpr::Literal(Value::Int64(0))),
        };
        let mut unval_constraints = TableConstraints::default();
        unval_constraints.checks.push(CheckConstraint {
            name: Some("ck_unval".to_owned()),
            expr: ck_id_pos.clone(),
            validated: false,
        });
        unval_constraints
            .foreign_keys
            .push(rizzdb_core::ForeignKeyConstraint {
                name: Some("fk_unval".to_owned()),
                columns: vec![ColumnId::new(0)],
                parent_table: TableId::new(1),
                parent_columns: vec![ColumnId::new(0)],
                on_delete: rizzdb_core::ForeignKeyAction::NoAction,
                on_update: rizzdb_core::ForeignKeyAction::Cascade,
                validated: false,
            });
        let unval_table = TableDef {
            id: TableId::new(2),
            name: rizzdb_core::ObjectName::in_public("items"),
            columns: vec![ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            }],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(IndexId::ZERO),
            storage: TableStorage::Lsm,
            evolution: Default::default(),
            constraints: unval_constraints,
        };
        let cases = vec![
            CatalogChange::CreateTable(unval_table),
            CatalogChange::AlterTable {
                table: TableId::new(2),
                change: SchemaChange::RenameTable {
                    name: "items_v2".to_owned(),
                },
            },
            CatalogChange::AlterTable {
                table: TableId::new(2),
                change: SchemaChange::SetColumnDefault {
                    column: ColumnId::new(0),
                    expr: rizzdb_core::CatalogExpr::Literal(Value::Int64(42)),
                },
            },
            CatalogChange::AlterTable {
                table: TableId::new(2),
                change: SchemaChange::AddCheck {
                    check: CheckConstraint {
                        name: Some("ck_pos".to_owned()),
                        expr: ck_id_pos,
                        validated: false,
                    },
                },
            },
            CatalogChange::AlterTable {
                table: TableId::new(2),
                change: SchemaChange::AddForeignKey {
                    fk: rizzdb_core::ForeignKeyConstraint {
                        name: Some("fk_p".to_owned()),
                        columns: vec![ColumnId::ZERO],
                        parent_table: TableId::new(1),
                        parent_columns: vec![ColumnId::ZERO],
                        on_delete: rizzdb_core::ForeignKeyAction::Restrict,
                        on_update: rizzdb_core::ForeignKeyAction::NoAction,
                        validated: false,
                    },
                },
            },
            CatalogChange::AlterTable {
                table: TableId::new(2),
                change: SchemaChange::DropCheck {
                    name: "ck_pos".to_owned(),
                },
            },
            CatalogChange::AlterTable {
                table: TableId::new(2),
                change: SchemaChange::DropForeignKey {
                    name: "fk_p".to_owned(),
                },
            },
            CatalogChange::AlterTable {
                table: TableId::new(2),
                change: SchemaChange::RenameConstraint {
                    old_name: "ck_a".to_owned(),
                    new_name: "ck_b".to_owned(),
                },
            },
            CatalogChange::AlterTable {
                table: TableId::new(2),
                change: SchemaChange::ValidateConstraint {
                    name: "ck_b".to_owned(),
                },
            },
            CatalogChange::RenameIndex {
                index: IndexId::new(3),
                name: "items_code_uq".to_owned(),
            },
        ];
        for (i, change) in cases.into_iter().enumerate() {
            let rec = Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(100 + i as u64),
                catalog_version: CatalogVersion::new(50 + i as u64),
                change,
            });
            let bytes = encode_record(&rec);
            assert_eq!(bytes[2], CATALOG_KIND_VERSION_12, "case {i}");
            assert_eq!(decode_record(&bytes).unwrap(), rec, "case {i}");
            let mut downgraded = bytes.clone();
            downgraded[2] = CATALOG_KIND_VERSION_11;
            assert!(decode_record(&downgraded).is_err(), "downgrade case {i}");
            let mut truncated = bytes;
            truncated.pop();
            assert!(decode_record(&truncated).is_err(), "truncate case {i}");
        }
    }

    #[test]
    fn catalog_v13_enum_records_values_and_history_roundtrip() {
        use crate::history::CatalogHistory;
        use crate::meta::DurableMeta;
        use rizzdb_core::{
            ArrayElemType, ArrayVal, ENUM_SORT_STEP, EnumDef, EnumPlacement, EnumTypeId, ViewDef,
            ViewDep,
        };

        let eid = EnumTypeId::new(1);
        let edef = EnumDef::new(
            eid,
            rizzdb_core::ObjectName::in_public("priority"),
            &["high", "medium", "low"],
        )
        .unwrap();
        let (altered, _) = edef
            .add_value("urgent", EnumPlacement::Before("high".into()), false)
            .unwrap();
        let altered = altered.rename_value("low", "trivial").unwrap();

        let enum_table = TableDef {
            id: TableId::new(10),
            name: rizzdb_core::ObjectName::in_public("tasks"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "prio".to_owned(),
                    data_type: DataType::Enum(eid),
                    nullable: false,
                },
                ColumnDef {
                    name: "tags".to_owned(),
                    data_type: DataType::Array(ArrayElemType::Enum(eid)),
                    nullable: true,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(IndexId::new(1)),
            storage: TableStorage::Column,
            evolution: Default::default(),
            constraints: Default::default(),
        };

        let view_with_enum_dep = ViewDef {
            name: rizzdb_core::ObjectName::in_public("v_tasks"),
            sql: "SELECT prio FROM tasks".to_owned(),
            columns: vec![("prio".to_owned(), DataType::Enum(eid))],
            deps: vec![ViewDep::Enum { id: eid }],
        };

        let v13_cases = [
            (CatalogChange::CreateEnum(edef.clone()), true),
            (CatalogChange::AlterEnum(altered.clone()), true),
            (CatalogChange::CreateTable(enum_table), false),
            (CatalogChange::CreateView(view_with_enum_dep), true),
            (
                CatalogChange::DropEnum {
                    id: eid,
                    name: rizzdb_core::ObjectName::in_public("priority"),
                },
                true,
            ),
        ];
        for (i, (change, gated_on_v13)) in v13_cases.iter().enumerate() {
            let rec = Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(200 + i as u64),
                catalog_version: CatalogVersion::new(10 + i as u64),
                change: change.clone(),
            });
            let bytes = encode_record(&rec);
            assert_eq!(bytes[2], CATALOG_KIND_VERSION_13, "v13 case {i}");
            assert_eq!(decode_record(&bytes).unwrap(), rec, "v13 case {i}");
            if *gated_on_v13 {
                let mut downgraded = bytes.clone();
                downgraded[2] = CATALOG_KIND_VERSION_12;
                assert!(decode_record(&downgraded).is_err(), "downgrade v13 {i}");
            }
        }

        // Value::Enum and Array(Enum) commit record round-trip.
        let ev_neg = Value::enum_val(eid, -ENUM_SORT_STEP);
        let ev_pos = Value::enum_val(eid, 2 * ENUM_SORT_STEP);
        let arr = ArrayVal::from_values(
            ArrayElemType::Enum(eid),
            &[2],
            &[1],
            &[ev_neg.clone(), ev_pos.clone()],
        )
        .unwrap();
        let commit_rec = Record::Commit(CommitRecord {
            txn_id: TxnId::new(1),
            commit_ts: Timestamp::new(300),
            catalog_version: CatalogVersion::new(10),
            mutations: vec![RowMutation {
                table: TableId::new(10),
                row_id: RowId::new(1),
                op: MutationOp::Put(Row::new(vec![Value::Int64(1), ev_neg, Value::Array(arr)])),
            }],
        });
        let commit_bytes = encode_record(&commit_rec);
        assert_eq!(decode_record(&commit_bytes).unwrap(), commit_rec);

        // CatalogHistory replay & meta_at preserve enums + enum_dropped across versions.
        let mut hist = CatalogHistory::from_meta(&DurableMeta::default()).unwrap();
        hist.push(&CatalogRecord {
            commit_ts: Timestamp::new(1),
            catalog_version: CatalogVersion::new(1),
            change: CatalogChange::CreateEnum(edef.clone()),
        })
        .unwrap();
        hist.push(&CatalogRecord {
            commit_ts: Timestamp::new(2),
            catalog_version: CatalogVersion::new(2),
            change: CatalogChange::AlterEnum(altered.clone()),
        })
        .unwrap();
        hist.push(&CatalogRecord {
            commit_ts: Timestamp::new(3),
            catalog_version: CatalogVersion::new(3),
            change: CatalogChange::DropEnum {
                id: eid,
                name: rizzdb_core::ObjectName::in_public("priority"),
            },
        })
        .unwrap();
        let m1 = hist.meta_at(Timestamp::new(1));
        assert_eq!(m1.enums.get(&eid), Some(&edef));
        let m2 = hist.meta_at(Timestamp::new(2));
        assert_eq!(m2.enums.get(&eid), Some(&altered));
        let m3 = hist.meta_at(Timestamp::new(3));
        assert_eq!(m3.enums.get(&eid), Some(&altered));
        assert_eq!(
            m3.lifecycle.enum_dropped.get(&eid),
            Some(&Timestamp::new(3))
        );
    }

    #[test]
    fn catalog_v14_partial_and_expression_index_roundtrip_and_downgrade_rejection() {
        use rizzdb_core::ast::CmpOp;
        use rizzdb_core::{CastTarget, IndexArithOp, IndexExpr, IndexKey};

        let pred = IndexExpr::And(
            Box::new(IndexExpr::Not(Box::new(IndexExpr::IsNull(Box::new(
                IndexExpr::Column(ColumnId::new(1)),
            ))))),
            Box::new(IndexExpr::Cmp {
                op: CmpOp::Gt,
                lhs: Box::new(IndexExpr::Column(ColumnId::new(2))),
                rhs: Box::new(IndexExpr::Literal(Value::Int64(0))),
            }),
        );
        let expr_key = IndexKey::Expr {
            expr: IndexExpr::Func {
                op: rizzdb_core::BuiltinScalarOp::Lower,
                args: vec![IndexExpr::Cast {
                    expr: Box::new(IndexExpr::Column(ColumnId::new(1))),
                    target: CastTarget::scalar(DataType::Text),
                }],
                result_type: Some(DataType::Text),
            },
            data_type: DataType::Text,
        };
        let arith_key = IndexKey::Expr {
            expr: IndexExpr::BinOp {
                op: IndexArithOp::Add,
                lhs: Box::new(IndexExpr::Column(ColumnId::new(2))),
                rhs: Box::new(IndexExpr::Literal(Value::Int64(1))),
                result_type: Some(DataType::Int64),
            },
            data_type: DataType::Int64,
        };
        let partial_expr_def = IndexDef {
            id: IndexId::new(42),
            name: "idx_partial_expr".to_owned(),
            table: TableId::new(7),
            kind: IndexKind::Ordered {
                keys: vec![IndexKey::Column(ColumnId::ZERO), expr_key, arith_key],
                desc: vec![false, true, false],
                unique: true,
                predicate: Some(pred),
            },
        };
        let rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(500),
            catalog_version: CatalogVersion::new(20),
            change: CatalogChange::CreateIndex(partial_expr_def),
        });
        let bytes = encode_record(&rec);
        assert_eq!(bytes[2], CATALOG_KIND_VERSION_14);
        assert_eq!(decode_record(&bytes).unwrap(), rec);

        // Downgrading the catalog version header to v13 must reject tag 6 cleanly.
        let mut downgraded = bytes.clone();
        downgraded[2] = CATALOG_KIND_VERSION_13;
        assert!(decode_record(&downgraded).is_err());

        // Plain ordered index stays on v1 (tags 2/4), not v14.
        let plain = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(501),
            catalog_version: CatalogVersion::new(21),
            change: CatalogChange::CreateIndex(IndexDef {
                id: IndexId::new(43),
                name: "idx_plain".to_owned(),
                table: TableId::new(7),
                kind: IndexKind::ordered_plain(vec![ColumnId::new(1)], vec![true], false),
            }),
        });
        let plain_bytes = encode_record(&plain);
        assert_eq!(plain_bytes[2], KIND_VERSION);
        assert_eq!(decode_record(&plain_bytes).unwrap(), plain);
    }

    #[test]
    fn catalog_v15_comments_and_set_default_fk_codec() {
        let targets = vec![
            rizzdb_core::CommentTarget::Table(TableId::new(3)),
            rizzdb_core::CommentTarget::Column {
                table: TableId::new(3),
                column: ColumnId::new(2),
            },
            rizzdb_core::CommentTarget::Index(IndexId::new(9)),
            rizzdb_core::CommentTarget::View(rizzdb_core::ObjectName::new("analytics", "v1")),
            rizzdb_core::CommentTarget::ViewColumn {
                view: rizzdb_core::ObjectName::new("analytics", "v1"),
                column: "total".to_owned(),
            },
            rizzdb_core::CommentTarget::Schema("analytics".to_owned()),
            rizzdb_core::CommentTarget::Enum(rizzdb_core::EnumTypeId::new(4)),
            rizzdb_core::CommentTarget::Constraint {
                table: TableId::new(3),
                name: "chk_pos".to_owned(),
            },
        ];
        for (i, target) in targets.into_iter().enumerate() {
            for comment in [Some(format!("doc #{i}")), None] {
                let rec = Record::Catalog(CatalogRecord {
                    commit_ts: Timestamp::new(600 + i as u64),
                    catalog_version: CatalogVersion::new(30 + i as u64),
                    change: CatalogChange::SetComment {
                        target: target.clone(),
                        comment,
                    },
                });
                let bytes = encode_record(&rec);
                assert_eq!(bytes[2], CATALOG_KIND_VERSION_15);
                assert_eq!(decode_record(&bytes).unwrap(), rec);

                // Downgrading the kind_version header to v14 must reject SetComment cleanly.
                let mut downgraded = bytes;
                downgraded[2] = CATALOG_KIND_VERSION_14;
                assert!(matches!(
                    decode_record(&downgraded),
                    Err(CodecError::CatalogVersionRequired {
                        min_version: CATALOG_KIND_VERSION_15,
                        ..
                    })
                ));
            }
        }

        // ForeignKeyAction::SetDefault in AddForeignKey promotes header to v15 and rejects v14.
        let fk = rizzdb_core::ForeignKeyConstraint {
            name: Some("child_pid_fkey".to_owned()),
            columns: vec![ColumnId::new(1)],
            parent_table: TableId::new(1),
            parent_columns: vec![ColumnId::new(0)],
            on_delete: rizzdb_core::ForeignKeyAction::SetDefault,
            on_update: rizzdb_core::ForeignKeyAction::NoAction,
            validated: true,
        };
        let fk_rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(650),
            catalog_version: CatalogVersion::new(40),
            change: CatalogChange::AlterTable {
                table: TableId::new(2),
                change: SchemaChange::AddForeignKey { fk: fk.clone() },
            },
        });
        let fk_bytes = encode_record(&fk_rec);
        assert_eq!(fk_bytes[2], CATALOG_KIND_VERSION_15);
        assert_eq!(decode_record(&fk_bytes).unwrap(), fk_rec);

        let mut downgraded_fk = fk_bytes;
        downgraded_fk[2] = CATALOG_KIND_VERSION_14;
        assert!(matches!(
            decode_record(&downgraded_fk),
            Err(CodecError::CatalogVersionRequired {
                min_version: CATALOG_KIND_VERSION_15,
                ..
            })
        ));

        // CreateTable with SetDefault FK promotes header to v15 and rejects v14; plain FK stays < v15.
        let mut tbl = TableDef {
            id: TableId::new(2),
            name: rizzdb_core::ObjectName::in_public("child"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "pid".to_owned(),
                    data_type: DataType::Int64,
                    nullable: true,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
            primary_key_index: None,
            storage: TableStorage::Reference,
            evolution: Default::default(),
            constraints: Default::default(),
        };
        tbl.constraints.foreign_keys.push(fk);
        let ct_rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(651),
            catalog_version: CatalogVersion::new(41),
            change: CatalogChange::CreateTable(tbl.clone()),
        });
        let ct_bytes = encode_record(&ct_rec);
        assert_eq!(ct_bytes[2], CATALOG_KIND_VERSION_15);
        assert_eq!(decode_record(&ct_bytes).unwrap(), ct_rec);
        let mut downgraded_ct = ct_bytes;
        downgraded_ct[2] = CATALOG_KIND_VERSION_14;
        assert!(decode_record(&downgraded_ct).is_err());

        // Plain CASCADE FK remains below v15 (byte-identical with earlier versions).
        tbl.constraints.foreign_keys[0].on_delete = rizzdb_core::ForeignKeyAction::Cascade;
        let plain_fk_rec = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(652),
            catalog_version: CatalogVersion::new(42),
            change: CatalogChange::CreateTable(tbl),
        });
        let plain_fk_bytes = encode_record(&plain_fk_rec);
        assert!(plain_fk_bytes[2] < CATALOG_KIND_VERSION_15);
        assert_eq!(decode_record(&plain_fk_bytes).unwrap(), plain_fk_rec);
    }

    #[test]
    fn enum_type_id_out_of_range_rejected_across_all_codec_paths() {
        use rizzdb_core::EnumTypeId;

        let bad_id = EnumTypeId::MAX_RAW + 1;

        // 1. ValueTag::Enum (tag 23).
        let mut w_val = Writer::new();
        w_val.u8(23);
        w_val.u32(bad_id);
        w_val.i64(0);
        let val_bytes = w_val.into_bytes();
        assert!(matches!(
            get_value(&mut Reader::new(&val_bytes)),
            Err(CodecError::Corrupt(_))
        ));

        // 2. CatalogChange::DropEnum (tag 35, kind_version 13).
        let drop_ok = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(700),
            catalog_version: CatalogVersion::new(50),
            change: CatalogChange::DropEnum {
                id: EnumTypeId::new(1),
                name: rizzdb_core::ObjectName::in_public("mood"),
            },
        });
        let mut drop_bad = encode_record(&drop_ok);
        // Header (3) + commit_ts (8) + catalog_version (8) + tag (1) = offset 20 for u32 id.
        let id_pos = drop_bad
            .windows(4)
            .rposition(|w| w == 1u32.to_le_bytes())
            .expect("encoded enum id");
        drop_bad[id_pos..id_pos + 4].copy_from_slice(&bad_id.to_le_bytes());
        assert!(matches!(
            decode_record(&drop_bad),
            Err(CodecError::Corrupt(_))
        ));

        // 3. CatalogChange::SetComment targeting CommentTarget::Enum (tag 36 -> target tag 6).
        let comment_ok = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(701),
            catalog_version: CatalogVersion::new(51),
            change: CatalogChange::SetComment {
                target: rizzdb_core::CommentTarget::Enum(EnumTypeId::new(42)),
                comment: Some("ok".to_owned()),
            },
        });
        let mut comment_bad = encode_record(&comment_ok);
        let cid_pos = comment_bad
            .windows(4)
            .rposition(|w| w == 42u32.to_le_bytes())
            .expect("encoded comment enum id");
        comment_bad[cid_pos..cid_pos + 4].copy_from_slice(&bad_id.to_le_bytes());
        assert!(matches!(
            decode_record(&comment_bad),
            Err(CodecError::Corrupt(_))
        ));

        // 4. CatalogChange::CreateEnum (tag 33) with out-of-range EnumTypeId.
        let create_ok = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(702),
            catalog_version: CatalogVersion::new(52),
            change: CatalogChange::CreateEnum(
                rizzdb_core::EnumDef::new(
                    EnumTypeId::new(77),
                    rizzdb_core::ObjectName::in_public("mood"),
                    &["a"],
                )
                .unwrap(),
            ),
        });
        let mut create_bad = encode_record(&create_ok);
        let cr_pos = create_bad
            .windows(4)
            .position(|w| w == 77u32.to_le_bytes())
            .expect("encoded create enum id");
        create_bad[cr_pos..cr_pos + 4].copy_from_slice(&bad_id.to_le_bytes());
        assert!(matches!(
            decode_record(&create_bad),
            Err(CodecError::Corrupt(_))
        ));

        // 5. DataType::Enum (tag 17) inside CreateTable.
        let tbl_ok = Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(703),
            catalog_version: CatalogVersion::new(53),
            change: CatalogChange::CreateTable(TableDef {
                id: TableId::new(9),
                name: rizzdb_core::ObjectName::in_public("t_enum"),
                columns: vec![ColumnDef {
                    name: "c".to_owned(),
                    data_type: DataType::Enum(EnumTypeId::new(88)),
                    nullable: false,
                }],
                primary_key: vec![ColumnId::new(0)],
                primary_key_index: None,
                storage: TableStorage::Reference,
                evolution: Default::default(),
                constraints: Default::default(),
            }),
        });
        let mut tbl_bad = encode_record(&tbl_ok);
        let dt_pos = tbl_bad
            .windows(4)
            .position(|w| w == 88u32.to_le_bytes())
            .expect("encoded data type enum id");
        tbl_bad[dt_pos..dt_pos + 4].copy_from_slice(&bad_id.to_le_bytes());
        assert!(matches!(
            decode_record(&tbl_bad),
            Err(CodecError::Corrupt(_))
        ));
    }

    #[test]
    fn format_v10_catalog_expr_and_sequence_id_roundtrip_and_rejects_v9() {
        assert_eq!(FORMAT_VERSION, 10);
        let dotted_pub = rizzdb_core::ObjectName::in_public("a.b");
        let schema_a_b = rizzdb_core::ObjectName::new("a", "b");
        let both_dotted = rizzdb_core::ObjectName::new("a.b", "c.d");
        assert_ne!(dotted_pub, schema_a_b);

        let mut tbl_constraints = TableConstraints::default();
        tbl_constraints.default_exprs.insert(
            ColumnId::ZERO,
            rizzdb_core::CatalogExpr::Func {
                op: rizzdb_core::BuiltinScalarOp::Nextval,
                args: vec![rizzdb_core::CatalogExpr::SequenceRef(
                    rizzdb_core::SequenceId::new(7),
                )],
                result_type: Some(DataType::Int64),
            },
        );
        tbl_constraints.checks.push(CheckConstraint::new(
            Some("ck_row_cmp".to_owned()),
            rizzdb_core::CatalogExpr::RowCompare {
                op: rizzdb_core::ast::CmpOp::Gt,
                lhs: vec![rizzdb_core::CatalogExpr::Column(ColumnId::ZERO)],
                rhs: vec![rizzdb_core::CatalogExpr::Literal(Value::Int64(0))],
            },
        ));
        tbl_constraints.checks.push(CheckConstraint::new(
            Some("ck_row_in".to_owned()),
            rizzdb_core::CatalogExpr::RowInList {
                lhs: vec![rizzdb_core::CatalogExpr::Column(ColumnId::ZERO)],
                rows: vec![
                    vec![rizzdb_core::CatalogExpr::Literal(Value::Int64(1))],
                    vec![rizzdb_core::CatalogExpr::Literal(Value::Int64(2))],
                ],
                negated: false,
            },
        ));

        let records = vec![
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(1),
                catalog_version: CatalogVersion::new(1),
                change: CatalogChange::CreateTable(TableDef {
                    id: TableId::new(0),
                    name: dotted_pub.clone(),
                    columns: vec![ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    }],
                    primary_key: vec![],
                    primary_key_index: None,
                    storage: Default::default(),
                    evolution: Default::default(),
                    constraints: tbl_constraints,
                }),
            }),
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(2),
                catalog_version: CatalogVersion::new(2),
                change: CatalogChange::CreateView(rizzdb_core::ViewDef {
                    name: both_dotted.clone(),
                    sql: "SELECT 1 AS x".to_owned(),
                    columns: vec![("x".to_owned(), DataType::Int64)],
                    deps: vec![
                        rizzdb_core::ViewDep::View {
                            name: dotted_pub.clone(),
                        },
                        rizzdb_core::ViewDep::Sequence {
                            id: rizzdb_core::SequenceId::new(7),
                        },
                    ],
                }),
            }),
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(3),
                catalog_version: CatalogVersion::new(3),
                change: CatalogChange::DropView {
                    name: both_dotted.clone(),
                },
            }),
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(4),
                catalog_version: CatalogVersion::new(4),
                change: CatalogChange::CreateSequence(rizzdb_core::SequenceDef {
                    id: rizzdb_core::SequenceId::new(7),
                    name: both_dotted.clone(),
                    data_type: DataType::Int64,
                    increment: 1,
                    min_value: 1,
                    max_value: i64::MAX,
                    start_value: 1,
                    cache: 1,
                    cycle: false,
                    last_value: 1,
                    is_called: false,
                    owned_by: Some((dotted_pub.clone(), "id".to_owned())),
                    owned_by_id: Some((TableId::new(0), ColumnId::ZERO)),
                    identity: None,
                }),
            }),
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(5),
                catalog_version: CatalogVersion::new(5),
                change: CatalogChange::DropSequence {
                    id: rizzdb_core::SequenceId::new(7),
                    name: both_dotted.clone(),
                },
            }),
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(6),
                catalog_version: CatalogVersion::new(6),
                change: CatalogChange::CreateEnum(
                    rizzdb_core::EnumDef::new(
                        rizzdb_core::EnumTypeId::new(1),
                        both_dotted.clone(),
                        &["x"],
                    )
                    .unwrap(),
                ),
            }),
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(7),
                catalog_version: CatalogVersion::new(7),
                change: CatalogChange::DropEnum {
                    id: rizzdb_core::EnumTypeId::new(1),
                    name: both_dotted.clone(),
                },
            }),
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(8),
                catalog_version: CatalogVersion::new(8),
                change: CatalogChange::SetComment {
                    target: rizzdb_core::CommentTarget::ViewColumn {
                        view: both_dotted,
                        column: "col.1".to_owned(),
                    },
                    comment: Some("dotted".to_owned()),
                },
            }),
        ];

        for rec in &records {
            let bytes = encode_record(rec);
            assert_eq!(bytes[0], FORMAT_VERSION);
            assert_eq!(decode_record(&bytes).unwrap(), *rec);
            let mut v9 = bytes.clone();
            v9[0] = 9;
            assert!(matches!(
                decode_record(&v9),
                Err(CodecError::UnsupportedVersion {
                    what: "format version",
                    version: 9,
                })
            ));
        }
    }

    proptest! {
        #![proptest_config(rizzdb_seed::proptest_config())]

        #[test]
        fn decoding_bytes_after_a_valid_prefix_never_panics(
            kind in 1u8..=2, tail in prop::collection::vec(any::<u8>(), 0..300)
        ) {
            let mut bytes = vec![FORMAT_VERSION, kind, KIND_VERSION];
            bytes.extend_from_slice(&tail);
            let _ = decode_record(&bytes);
        }
    }
}
