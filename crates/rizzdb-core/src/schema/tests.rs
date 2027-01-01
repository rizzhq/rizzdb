use std::borrow::Cow;

use super::*;
use crate::bands::Bands;
use crate::range::KeyRange;

fn col(name: &str, data_type: DataType, nullable: bool) -> ColumnDef {
    ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    }
}

fn items() -> TableDef {
    TableDef {
        id: TableId::ZERO,
        name: ObjectName::in_public("items"),
        columns: vec![
            col("id", DataType::Int64, false),
            col("category", DataType::Text, false),
            col("value", DataType::Float64, true),
        ],
        primary_key: vec![ColumnId::ZERO],
        primary_key_index: Some(IndexId::ZERO),
        storage: Default::default(),
        evolution: Default::default(),
        constraints: Default::default(),
    }
}

fn schema_error(def: &TableDef) -> String {
    match def.validate() {
        Err(Error::InvalidSchema { message, .. }) => message,
        other => panic!("expected InvalidSchema, got {other:?}"),
    }
}

/// Columns of `Decimal`, `Date`, and `Timestamp` are accepted (created or added), as key and
/// index columns too; `DataType::is_valid` is checked; `check_row` and `ADD` defaults check
/// values with `DataType::admits`.
#[test]
fn new_types_are_columns_keys_and_index_columns() {
    for t in [
        DataType::decimal(12, 2).unwrap(),
        DataType::Date,
        DataType::Timestamp,
    ] {
        let mut d = items();
        d.columns[2].data_type = t;
        assert_eq!(d.validate(), Ok(()), "{t:?}");
        let add = SchemaChange::AddColumn {
            column: col("n", t, true),
            default: Value::Null,
        };
        assert!(items().evolve(&add, Timestamp::new(2), 2).is_ok(), "{t:?}");
        d.columns[2].nullable = false;
        d.primary_key = vec![ColumnId::new(2)];
        assert_eq!(d.validate(), Ok(()), "{t:?} key");
        let index = IndexDef {
            id: IndexId::ZERO,
            name: "i".to_owned(),
            table: d.id,
            kind: IndexKind::Bitmap {
                columns: vec![BitmapColumn::plain(ColumnId::new(2))],
            },
        };
        assert_eq!(index.validate(&d), Ok(()), "{t:?} index");
    }
    let d = DataType::decimal(4, 2).unwrap();
    let add = |default: Value| SchemaChange::AddColumn {
        column: col("n", d, false),
        default,
    };
    assert!(
        items()
            .evolve(
                &add(Value::decimal(9_999, 2).unwrap()),
                Timestamp::new(2),
                2
            )
            .is_ok()
    );
    for bad in [
        Value::decimal(10_000, 2).unwrap(),
        Value::decimal(5, 3).unwrap(),
    ] {
        assert!(items().evolve(&add(bad), Timestamp::new(2), 2).is_err());
    }
    // `DataType::is_valid` is checked.
    let bad = DataType::Decimal {
        precision: 3,
        scale: 4,
    };
    let mut d = items();
    d.columns[2].data_type = bad;
    assert!(schema_error(&d).contains("invalid column type"));
    let add = SchemaChange::AddColumn {
        column: col("n", bad, true),
        default: Value::Null,
    };
    assert!(matches!(
        items().evolve(&add, Timestamp::new(2), 2),
        Err(Error::InvalidSchema { message, .. }) if message.contains("invalid type")
    ));
    let wrong = SchemaChange::AddColumn {
        column: col("n", DataType::Int64, false),
        default: Value::decimal(1, 0).unwrap(),
    };
    assert!(items().evolve(&wrong, Timestamp::new(2), 2).is_err());
    let row = Row::new(vec![
        Value::date_days(1).unwrap(),
        Value::text("c"),
        Value::Null,
    ]);
    assert_eq!(
        items().check_row(&row),
        Err(Error::TypeMismatch {
            column: ColumnId::ZERO
        })
    );
}

#[test]
fn valid_table() {
    assert_eq!(items().validate(), Ok(()));
    for data_type in [DataType::Text, DataType::Bool] {
        let mut d = items();
        d.columns[0].data_type = data_type;
        assert_eq!(d.validate(), Ok(()), "{data_type:?} primary key");
    }
}

#[test]
fn validate_rules() {
    let mut d = items();
    d.name.name.clear();
    assert_eq!(schema_error(&d), "empty table name");

    let mut d = items();
    d.columns.clear();
    assert_eq!(schema_error(&d), "table has no columns");

    let mut d = items();
    d.columns[1].name.clear();
    assert_eq!(schema_error(&d), "empty column name");

    let mut d = items();
    d.columns[2].name = "id".to_owned();
    assert_eq!(schema_error(&d), "duplicate column name");

    let mut d = items();
    d.primary_key = vec![ColumnId::new(3)];
    assert_eq!(schema_error(&d), "primary key column out of range");

    let mut d = items();
    d.primary_key = vec![ColumnId::new(2)];
    assert_eq!(schema_error(&d), "primary key column is nullable");

    let mut d = items();
    d.columns[2].nullable = false;
    d.primary_key = vec![ColumnId::new(2)];
    assert_eq!(
        schema_error(&d),
        "primary key column must be of a key type (Int64, Bool, Text, Decimal, Date, Timestamp)"
    );

    let mut d = items();
    d.columns[1].data_type = DataType::Json;
    d.primary_key = vec![ColumnId::new(1)];
    assert_eq!(
        schema_error(&d),
        "primary key column must be of a key type (Int64, Bool, Text, Decimal, Date, Timestamp)"
    );

    let mut d = items();
    d.columns = (0..=u32::from(u16::MAX))
        .map(|i| col(&format!("c{i}"), DataType::Int64, false))
        .collect();
    assert_eq!(schema_error(&d), "too many columns");
}

#[test]
fn check_row_rules() {
    let d = items();
    let ok = Row::new(vec![Value::Int64(1), Value::text("a"), Value::Null]);
    assert_eq!(d.check_row(&ok), Ok(()));
    assert_eq!(
        d.key_of(&ok),
        Some(Key::encode(&d, &[Value::Int64(1)]).unwrap())
    );
    assert_eq!(
        d.check_row(&Row::new(vec![Value::Int64(1)])),
        Err(Error::ArityMismatch {
            expected: 3,
            actual: 1
        })
    );
    assert_eq!(
        d.check_row(&Row::new(vec![Value::Int64(1), Value::Null, Value::Null])),
        Err(Error::NullViolation {
            column: ColumnId::new(1)
        })
    );
    assert_eq!(
        d.check_row(&Row::new(vec![
            Value::Int64(1),
            Value::text("a"),
            Value::Int64(2)
        ])),
        Err(Error::TypeMismatch {
            column: ColumnId::new(2)
        })
    );
}

/// Composite keys of 1–16 distinct live NOT NULL key-type columns, in key order (docs/internals/storage-and-wal.md
/// decision 3); no key column can be dropped; `key_of`, `key_types`, and the `Key`/`KeyRange`
/// wrappers (errors name the key column).
#[test]
fn composite_primary_keys() {
    let mut d = items();
    d.columns[2].nullable = false;
    d.columns[2].data_type = DataType::decimal(12, 2).unwrap();
    d.primary_key = vec![ColumnId::new(1), ColumnId::new(2), ColumnId::ZERO];
    assert_eq!(d.validate(), Ok(()));
    assert!(d.is_key_column(ColumnId::new(2)) && d.is_key_column(ColumnId::ZERO));
    assert_eq!(
        d.key_types(),
        [
            DataType::Text,
            DataType::decimal(12, 2).unwrap(),
            DataType::Int64
        ]
    );
    let price = Value::decimal(250, 2).unwrap();
    let row = Row::new(vec![Value::Int64(7), Value::text("a"), price.clone()]);
    let values = [Value::text("a"), price.clone(), Value::Int64(7)];
    let key = d.key_of(&row).unwrap();
    assert_eq!(key, Key::encode(&d, &values).unwrap());
    assert_eq!(key, Key::encode_typed(&d.key_types(), &values).unwrap());
    assert_eq!(key.decode(&d), Some(values.to_vec()));
    assert_eq!(key.display(&d), "('a', decimal'2.50', 7)");
    // Errors name the key column, not the component's position.
    assert_eq!(
        Key::encode(&d, &[Value::text("a"), Value::Null, Value::Int64(7)]),
        Err(Error::NullViolation {
            column: ColumnId::new(2)
        })
    );
    assert_eq!(
        Key::encode(&d, &[Value::text("a"), price.clone(), Value::text("x")]),
        Err(Error::TypeMismatch {
            column: ColumnId::ZERO
        })
    );
    assert!(matches!(
        Key::encode(&d, &values[..2]),
        Err(Error::ArityMismatch {
            expected: 3,
            actual: 2
        })
    ));
    let prefix = KeyRange::prefix(&d, &values[..1]).unwrap();
    assert!(prefix.contains(&key));
    assert!(
        !prefix.contains(&Key::encode(&d, &[Value::text("b"), price, Value::Int64(0)]).unwrap())
    );
    assert_eq!(
        KeyRange::from_values(
            &d,
            std::ops::Bound::Included(&[Value::Int64(1)][..]),
            std::ops::Bound::Unbounded
        ),
        Err(Error::TypeMismatch {
            column: ColumnId::new(1)
        })
    );
    // Evolve: no key column can be dropped; other columns can.
    for c in [0, 1, 2] {
        let drop = SchemaChange::DropColumn {
            column: ColumnId::new(c),
        };
        assert!(
            matches!(
                d.evolve(&drop, Timestamp::new(2), 2),
                Err(Error::InvalidSchema { message, .. }) if message == "a primary key column cannot be dropped"
            ),
            "{c}"
        );
    }
    let add = SchemaChange::AddColumn {
        column: col("x", DataType::Int64, true),
        default: Value::Null,
    };
    let d2 = d.evolve(&add, Timestamp::new(2), 2).unwrap();
    let drop_x = SchemaChange::DropColumn {
        column: ColumnId::new(3),
    };
    assert!(d2.evolve(&drop_x, Timestamp::new(3), 3).is_ok());
    // Sixteen columns are the most.
    let mut wide = items();
    wide.columns = (0..17)
        .map(|i| col(&format!("c{i}"), DataType::Int64, false))
        .collect();
    wide.primary_key = (0..16).map(ColumnId::new).collect();
    assert_eq!(wide.validate(), Ok(()));
    wide.primary_key.push(ColumnId::new(16));
    assert_eq!(schema_error(&wide), "primary key has more than 16 columns");
}

#[test]
fn composite_key_validate_rules() {
    let key = |cols: &[u16]| {
        let mut d = items();
        d.primary_key = cols.iter().copied().map(ColumnId::new).collect();
        d.primary_key_index = (!cols.is_empty()).then_some(IndexId::ZERO);
        d
    };
    let keyless = key(&[]);
    assert_eq!(keyless.validate(), Ok(()));
    assert!(!keyless.has_primary_key());
    assert_eq!(
        keyless.key_of(&Row::new(vec![
            Value::Int64(1),
            Value::text("a"),
            Value::Null
        ])),
        None
    );
    assert!(matches!(
        Key::encode(&keyless, &[]),
        Err(Error::InvalidQuery { .. })
    ));
    assert_eq!(
        schema_error(&key(&[0, 1, 0])),
        "duplicate primary key column"
    );
    assert_eq!(
        schema_error(&key(&[1, 3])),
        "primary key column out of range"
    );
    assert_eq!(
        schema_error(&key(&[0, 2])),
        "primary key column is nullable"
    );
    let mut d = key(&[1, 0]);
    assert_eq!(d.validate(), Ok(()));
    d.evolution
        .dropped
        .insert(ColumnId::ZERO, Timestamp::new(1));
    assert_eq!(schema_error(&d), "primary key column is dropped");
    let mut d = key(&[0, 2]);
    d.columns[2].nullable = false;
    assert_eq!(
        schema_error(&d),
        "primary key column must be of a key type (Int64, Bool, Text, Decimal, Date, Timestamp)"
    );
}

/// `evolve` builds the next definition (add with default, rename, drop) and `conform` /
/// `slot` read rows stored under older definitions.
#[test]
fn evolve_conform_and_slot() {
    let d = items();
    let add = SchemaChange::AddColumn {
        column: col("n", DataType::Int64, false),
        default: Value::Int64(9),
    };
    let d2 = d.evolve(&add, Timestamp::new(4), 2).unwrap();
    let n = ColumnId::new(3);
    assert_eq!(d2.columns.len(), 4);
    assert_eq!(d2.default_of(n), &Value::Int64(9));
    assert_eq!(d2.evolution.shape_version, 2);
    let old = Row::new(vec![Value::Int64(1), Value::text("a"), Value::float(1.0)]);
    let padded = d2.conform(&old);
    assert_eq!(padded.values()[3], Value::Int64(9));
    assert_eq!(old.slot(&d2, n), &Value::Int64(9));
    assert!(matches!(d.conform(&old), Cow::Borrowed(_)), "no copy");
    // Cut: a definition older than the row.
    let new = Row::new(vec![
        Value::Int64(1),
        Value::text("a"),
        Value::Null,
        Value::Int64(3),
    ]);
    assert_eq!(d.conform(&new).values().len(), 3);
    // Rename keeps the shape; the old name is free again.
    let r = SchemaChange::RenameColumn {
        column: ColumnId::new(1),
        name: "cat".to_owned(),
    };
    let d3 = d2.evolve(&r, Timestamp::new(5), 3).unwrap();
    assert_eq!(d3.evolution.shape_version, 2);
    assert_eq!(d3.live_column_named("cat"), Some(ColumnId::new(1)));
    assert_eq!(d3.live_column_named("category"), None);
    // Drop: the slot reads Null, is not live, accepts Null though NOT NULL.
    let drop = SchemaChange::DropColumn {
        column: ColumnId::new(1),
    };
    let d4 = d3.evolve(&drop, Timestamp::new(6), 4).unwrap();
    assert!(d4.is_dropped(ColumnId::new(1)));
    assert_eq!(new.slot(&d4, ColumnId::new(1)), &Value::Null);
    assert_eq!(d4.conform(&new).values()[1], Value::Null);
    assert_eq!(d4.live_columns().count(), 3);
    let written = Row::new(vec![
        Value::Int64(2),
        Value::Null,
        Value::Null,
        Value::Int64(1),
    ]);
    assert_eq!(d4.check_row(&written), Ok(()));
    assert!(d4.check_row(&new).is_err(), "a dropped slot must be Null");
    // A dropped name can be reused; rejected changes.
    let reuse = SchemaChange::AddColumn {
        column: col("cat", DataType::Text, true),
        default: Value::Null,
    };
    assert!(d4.evolve(&reuse, Timestamp::new(7), 5).is_ok());
    for bad in [
        SchemaChange::DropColumn {
            column: ColumnId::ZERO,
        },
        drop.clone(),
        SchemaChange::RenameColumn {
            column: ColumnId::new(2),
            name: "id".to_owned(),
        },
        SchemaChange::AddColumn {
            column: col("x", DataType::Int64, true),
            default: Value::text("no"),
        },
    ] {
        assert!(d4.evolve(&bad, Timestamp::new(7), 5).is_err(), "{bad:?}");
    }
    // Representations on a dropped slot are rejected.
    let i = IndexDef {
        id: IndexId::new(0),
        name: "i".to_owned(),
        table: TableId::ZERO,
        kind: IndexKind::Bitmap {
            columns: vec![BitmapColumn::plain(ColumnId::new(1))],
        },
    };
    assert!(i.validate(&d4).is_err());
    let o = IndexDef {
        kind: IndexKind::ordered_plain(vec![ColumnId::new(1)], vec![false], false),
        ..i
    };
    assert!(
        o.validate(&d4).is_err(),
        "an ordered index on a dropped slot"
    );
}

/// Ordered-index validation (`ADR-0029`, `docs/internals/indexes-and-segments.md`).
#[test]
fn ordered_index_rules() {
    let table = TableDef {
        id: TableId::ZERO,
        name: ObjectName::in_public("t"),
        columns: vec![
            col("k", DataType::Int64, false),
            col("f", DataType::Float64, true),
            col("j", DataType::Json, true),
            col("s", DataType::Text, false),
        ],
        primary_key: vec![ColumnId::ZERO, ColumnId::new(3)],
        primary_key_index: Some(IndexId::new(99)),
        storage: TableStorage::default(),
        evolution: Evolution::default(),
        constraints: Default::default(),
    };
    let ordered = |columns: &[u16], unique: bool| IndexDef {
        id: IndexId::ZERO,
        name: "o".to_owned(),
        table: TableId::ZERO,
        kind: IndexKind::ordered_plain(
            columns.iter().copied().map(ColumnId::new).collect(),
            vec![false; columns.len()],
            unique,
        ),
    };
    let message = |d: IndexDef| match d.validate(&table) {
        Err(Error::InvalidSchema { message, .. }) => message,
        other => panic!("expected InvalidSchema, got {other:?}"),
    };
    // Float64 and nullable columns are allowed; Json is not.
    assert!(ordered(&[1], true).validate(&table).is_ok());
    assert!(ordered(&[1, 0], false).validate(&table).is_ok());
    assert!(message(ordered(&[2], false)).contains("key type or Float64"));
    assert!(message(ordered(&[9], false)).contains("out of range"));
    assert!(message(ordered(&[0, 3], false)).contains("exactly the primary key"));
    // Mixed-direction DESC on composite PK columns has a distinct sort order and is allowed.
    assert!(
        IndexDef {
            id: IndexId::ZERO,
            name: "pk_desc".to_owned(),
            table: TableId::ZERO,
            kind: IndexKind::ordered_plain(
                vec![ColumnId::ZERO, ColumnId::new(3)],
                vec![true, false],
                false,
            ),
        }
        .validate(&table)
        .is_ok()
    );
    // Mismatched desc length is rejected.
    assert!(
        message(IndexDef {
            id: IndexId::ZERO,
            name: "bad_desc".to_owned(),
            table: TableId::ZERO,
            kind: IndexKind::ordered_plain(vec![ColumnId::new(1)], vec![], false),
        })
        .contains("desc length")
    );
    // A unique list that includes every key column in a different order/superset is allowed.
    assert!(ordered(&[3, 1, 0], true).validate(&table).is_ok());
    assert!(ordered(&[3, 1, 0], false).validate(&table).is_ok());
    assert!(ordered(&[3, 1], true).validate(&table).is_ok());
    assert!(message(ordered(&[1; 17], false)).contains("1 to 16"));
    // Partial unique covering PK and column appearing in both plain key and expr/pred are allowed.
    let partial_expr = IndexDef {
        id: IndexId::new(2),
        name: "pe".to_owned(),
        table: TableId::ZERO,
        kind: IndexKind::Ordered {
            keys: vec![
                IndexKey::Column(ColumnId::ZERO),
                IndexKey::Expr {
                    expr: IndexExpr::Func {
                        op: crate::BuiltinScalarOp::Lower,
                        args: vec![IndexExpr::Column(ColumnId::new(3))],
                        result_type: Some(DataType::Text),
                    },
                    data_type: DataType::Text,
                },
            ],
            desc: vec![false, true],
            unique: true,
            predicate: Some(IndexExpr::Not(Box::new(IndexExpr::IsNull(Box::new(
                IndexExpr::Column(ColumnId::new(1)),
            ))))),
        },
    };
    assert!(partial_expr.validate(&table).is_ok());
    assert!(partial_expr.is_partial() && partial_expr.has_expressions());
    assert!(!partial_expr.is_constraint_eligible_unique());
    assert_eq!(
        partial_expr.referenced_columns(),
        vec![ColumnId::ZERO, ColumnId::new(1), ColumnId::new(3)]
    );
    let def = ordered(&[1, 0], true);
    assert_eq!(def.columns(), [ColumnId::new(1), ColumnId::ZERO]);
    assert!(def.is_ordered() && def.is_unique() && def.is_constraint_eligible_unique());
    assert_eq!(
        def.plain_full_ordered_columns(),
        Some(vec![ColumnId::new(1), ColumnId::ZERO])
    );
    // An ordered index has no bitmap positions (as a bitmap index has no ordered columns),
    // not a panic.
    assert!(def.bitmap_positions().is_empty());
    assert_eq!(def.bitmap_column(), None);
    let bitmap = IndexDef::bitmap(IndexId::ZERO, "b", TableId::ZERO, ColumnId::ZERO);
    assert_eq!(bitmap.columns(), [ColumnId::ZERO]);
    assert_eq!(
        bitmap.bitmap_column().map(|p| p.column),
        Some(ColumnId::ZERO)
    );
    assert!(!bitmap.is_ordered());
    assert!(bitmap.is_plain_bitmap());
}

/// Bitmap-index validation over positions and bands.
#[test]
fn bitmap_index_rules() {
    let mut table = TableDef {
        id: TableId::ZERO,
        name: ObjectName::in_public("t"),
        columns: vec![
            col("k", DataType::Int64, false),
            col("n", DataType::Int64, false),
            col("s", DataType::Text, false),
            col("p", DataType::decimal(12, 2).unwrap(), false),
            col("d", DataType::Date, false),
            col("ts", DataType::Timestamp, false),
            col("f", DataType::Float64, false),
            col("null", DataType::Int64, true),
        ],
        primary_key: vec![ColumnId::ZERO],
        primary_key_index: Some(IndexId::ZERO),
        storage: TableStorage::default(),
        evolution: Evolution::default(),
        constraints: Default::default(),
    };
    let int = |v: i64| Value::Int64(v);
    let banded = |c: u16, bounds: Vec<Value>| BitmapColumn {
        column: ColumnId::new(c),
        bands: Some(Bands::new(table.columns[usize::from(c)].data_type, bounds).unwrap()),
    };
    let plain = |c: u16| BitmapColumn::plain(ColumnId::new(c));
    let def = |columns: Vec<BitmapColumn>| IndexDef {
        id: IndexId::ZERO,
        name: "b".to_owned(),
        table: TableId::ZERO,
        kind: IndexKind::Bitmap { columns },
    };
    let message = |d: IndexDef, t: &TableDef| match d.validate(t) {
        Err(Error::InvalidSchema { message, .. }) => message,
        other => panic!("expected InvalidSchema, got {other:?}"),
    };
    let repeated = def(vec![
        plain(1),
        plain(2),
        banded(3, vec![Value::decimal(1_000, 2).unwrap()]),
        banded(4, vec![Value::date_days(10).unwrap()]),
        banded(5, vec![Value::timestamp_micros(0).unwrap()]),
        banded(1, vec![int(1)]),
    ]);
    assert!(message(repeated, &table).contains("repeated"));
    let six = def(vec![
        plain(1),
        plain(2),
        banded(3, vec![Value::decimal(1_000, 2).unwrap()]),
        banded(4, vec![Value::date_days(10).unwrap()]),
        banded(5, vec![Value::timestamp_micros(0).unwrap()]),
        plain(0),
    ]);
    assert_eq!(six.validate(&table), Ok(()));
    assert_eq!(six.columns().len(), 6);
    assert_eq!(six.bitmap_positions()[2].bands.as_ref().unwrap().len(), 1);
    assert!(!six.is_plain_bitmap());
    assert!(message(def(Vec::new()), &table).contains("1 to 16"));
    // 17 positions (the table is widened so they are distinct).
    let mut wide = table.clone();
    for i in 0..17 {
        wide.columns
            .push(col(&format!("w{i}"), DataType::Int64, false));
    }
    let seventeen: Vec<BitmapColumn> = (8..25).map(plain).collect();
    assert!(message(def(seventeen), &wide).contains("1 to 16"));
    assert_eq!(def((8..24).map(plain).collect()).validate(&wide), Ok(()));
    assert!(message(def(vec![plain(7)]), &table).contains("NOT NULL"));
    assert!(message(def(vec![plain(6)]), &table).contains("index type"));
    assert!(message(def(vec![plain(9)]), &table).contains("out of range"));
    // Bands of another type than the column's (a banded Text, an Int64 bound on a Date).
    let text = BitmapColumn {
        column: ColumnId::new(2),
        bands: Some(Bands::new(DataType::Int64, vec![int(1)]).unwrap()),
    };
    assert!(message(def(vec![text]), &table).contains("banded"));
    let date = BitmapColumn {
        column: ColumnId::new(4),
        bands: Some(Bands::new(DataType::Int64, vec![int(1)]).unwrap()),
    };
    assert!(message(def(vec![date]), &table).contains("banded"));
    // A Decimal bound of another scale than the column's.
    let scale = BitmapColumn {
        column: ColumnId::new(3),
        bands: Some(
            Bands::new(
                DataType::decimal(12, 1).unwrap(),
                vec![Value::decimal(10, 1).unwrap()],
            )
            .unwrap(),
        ),
    };
    assert!(message(def(vec![scale]), &table).contains("banded"));
    // A dropped column.
    table = table
        .evolve(
            &SchemaChange::DropColumn {
                column: ColumnId::new(1),
            },
            Timestamp::new(2),
            2,
        )
        .unwrap();
    assert!(message(def(vec![plain(1)]), &table).contains("dropped"));
}

#[test]
fn check_constraint_binds_column_id_across_rename_and_blocks_drop() {
    use crate::ast::CmpOp;
    use crate::{BuiltinScalarOp, CastTarget, CatalogExpr};

    let ck_amount = CatalogExpr::And(
        Box::new(CatalogExpr::Cmp {
            op: CmpOp::Gt,
            lhs: Box::new(CatalogExpr::Column(ColumnId::new(1))),
            rhs: Box::new(CatalogExpr::Literal(Value::Int64(0))),
        }),
        Box::new(CatalogExpr::Cmp {
            op: CmpOp::Lt,
            lhs: Box::new(CatalogExpr::Column(ColumnId::new(1))),
            rhs: Box::new(CatalogExpr::Literal(Value::Int64(1000))),
        }),
    );
    let ck_status = CatalogExpr::Cmp {
        op: CmpOp::Ne,
        lhs: Box::new(CatalogExpr::Column(ColumnId::new(2))),
        rhs: Box::new(CatalogExpr::Literal(Value::text("status"))),
    };
    let ck_lower = CatalogExpr::And(
        Box::new(CatalogExpr::Cmp {
            op: CmpOp::Ne,
            lhs: Box::new(CatalogExpr::Func {
                op: BuiltinScalarOp::Lower,
                args: vec![CatalogExpr::Column(ColumnId::new(3))],
                result_type: Some(DataType::Text),
            }),
            rhs: Box::new(CatalogExpr::Literal(Value::text("lower"))),
        }),
        Box::new(CatalogExpr::Cmp {
            op: CmpOp::Gt,
            lhs: Box::new(CatalogExpr::Cast {
                expr: Box::new(CatalogExpr::Column(ColumnId::new(1))),
                target: CastTarget::scalar(DataType::Int32),
            }),
            rhs: Box::new(CatalogExpr::Literal(Value::Int32(0))),
        }),
    );
    let ck_quoted = CatalogExpr::Cmp {
        op: CmpOp::Ge,
        lhs: Box::new(CatalogExpr::Column(ColumnId::new(4))),
        rhs: Box::new(CatalogExpr::Literal(Value::Int64(0))),
    };

    let mut table = TableDef {
        id: TableId::ZERO,
        name: ObjectName::in_public("orders"),
        columns: vec![
            col("id", DataType::Int64, false),
            col("amount", DataType::Int64, false),
            col("status", DataType::Text, false),
            col("lower", DataType::Text, false),
            col("order", DataType::Int64, false),
        ],
        primary_key: vec![ColumnId::ZERO],
        primary_key_index: Some(IndexId::ZERO),
        storage: TableStorage::Lsm,
        evolution: Default::default(),
        constraints: TableConstraints {
            checks: vec![
                CheckConstraint::new(Some("ck_amount".to_owned()), ck_amount.clone()),
                CheckConstraint::new(Some("ck_status".to_owned()), ck_status.clone()),
                CheckConstraint::new(Some("ck_lower".to_owned()), ck_lower.clone()),
                CheckConstraint::new(Some("ck_quoted".to_owned()), ck_quoted.clone()),
            ],
            ..TableConstraints::default()
        },
    };

    // Dropping a checked column fails atomically inside `evolve`.
    assert!(
        table
            .evolve(
                &SchemaChange::DropColumn {
                    column: ColumnId::new(1),
                },
                Timestamp::new(2),
                2,
            )
            .is_err()
    );

    // Renaming `amount` -> `total amount` requires zero IR mutation and deparses live names.
    table = table
        .evolve(
            &SchemaChange::RenameColumn {
                column: ColumnId::new(1),
                name: "total amount".to_owned(),
            },
            Timestamp::new(3),
            3,
        )
        .unwrap();
    assert_eq!(table.constraints.checks[0].expr, ck_amount);
    assert_eq!(
        table.constraints.checks[0].expr.format_sql(&table),
        "((\"total amount\" > 0) AND (\"total amount\" < 1000))"
    );

    // Renaming `status` -> `state` leaves string literal `'status'` untouched.
    table = table
        .evolve(
            &SchemaChange::RenameColumn {
                column: ColumnId::new(2),
                name: "state".to_owned(),
            },
            Timestamp::new(4),
            4,
        )
        .unwrap();
    assert_eq!(
        table.constraints.checks[1].expr.format_sql(&table),
        "(state <> 'status')"
    );

    // Renaming `lower` -> `label` leaves `lower(` function name untouched.
    table = table
        .evolve(
            &SchemaChange::RenameColumn {
                column: ColumnId::new(3),
                name: "label".to_owned(),
            },
            Timestamp::new(5),
            5,
        )
        .unwrap();
    assert_eq!(
        table.constraints.checks[2].expr.format_sql(&table),
        "((lower(label) <> 'lower') AND (CAST(\"total amount\" AS INT) > 0))"
    );

    // Renaming quoted keyword column `"order"` -> `seq` deparses cleanly.
    table = table
        .evolve(
            &SchemaChange::RenameColumn {
                column: ColumnId::new(4),
                name: "seq".to_owned(),
            },
            Timestamp::new(6),
            6,
        )
        .unwrap();
    assert_eq!(
        table.constraints.checks[3].expr.format_sql(&table),
        "(seq >= 0)"
    );

    // Adding a new column with old name `amount` can be dropped freely while `"total amount"`
    // remains protected by its CHECK constraint.
    table = table
        .evolve(
            &SchemaChange::AddColumn {
                column: col("amount", DataType::Int64, true),
                default: Value::Null,
            },
            Timestamp::new(7),
            7,
        )
        .unwrap();
    assert!(
        table
            .evolve(
                &SchemaChange::DropColumn {
                    column: ColumnId::new(1),
                },
                Timestamp::new(8),
                8,
            )
            .is_err()
    );
    table = table
        .evolve(
            &SchemaChange::DropColumn {
                column: ColumnId::new(5),
            },
            Timestamp::new(8),
            8,
        )
        .unwrap();
    assert!(table.is_dropped(ColumnId::new(5)));
}

#[test]
fn enum_def_lifecycle_validation_bisection_and_table_schema() {
    use crate::{ArrayElemType, EnumTypeId};

    let id = EnumTypeId::new(7);
    let mut def = EnumDef::new(
        id,
        ObjectName::in_public("priority"),
        &["high", "medium", "low"],
    )
    .unwrap();
    assert_eq!(def.schema_name(), "public");
    assert_eq!(def.local_name(), "priority");
    assert_eq!(def.labels.len(), 3);
    assert_eq!(def.labels[0].sort_order, ENUM_SORT_STEP);
    assert_eq!(def.labels[1].sort_order, 2 * ENUM_SORT_STEP);
    assert_eq!(def.labels[2].sort_order, 3 * ENUM_SORT_STEP);
    assert_eq!(def.label_of(ENUM_SORT_STEP), Some("high"));
    assert_eq!(def.sort_order_of("medium"), Some(2 * ENUM_SORT_STEP));
    assert_eq!(def.sort_order_of("HIGH"), None); // case-sensitive
    assert_eq!(def.first_value(), Some(Value::enum_val(id, ENUM_SORT_STEP)));
    assert_eq!(
        def.last_value(),
        Some(Value::enum_val(id, 3 * ENUM_SORT_STEP))
    );
    assert_eq!(def.all_values().len(), 3);
    assert_eq!(
        def.parse_value("low").unwrap(),
        Value::enum_val(id, 3 * ENUM_SORT_STEP)
    );
    assert!(def.parse_value("unknown").is_err());

    // Empty enum is valid in PostgreSQL.
    let empty = EnumDef::new(
        EnumTypeId::new(8),
        ObjectName::new("app", "empty_enum"),
        &[],
    )
    .unwrap();
    assert_eq!(empty.schema_name(), "app");
    assert_eq!(empty.local_name(), "empty_enum");
    assert_eq!(empty.first_value(), None);
    assert_eq!(empty.last_value(), None);

    // Validation failures: empty name, duplicate label, >63-byte UTF-8 label.
    assert!(EnumDef::new(id, ObjectName::in_public(""), &["a"]).is_err());
    assert!(EnumDef::new(id, ObjectName::in_public("dup"), &["a", "a"]).is_err());
    let long_label = "x".repeat(MAX_ENUM_LABEL_BYTES + 1);
    assert!(EnumDef::new(id, ObjectName::in_public("long"), &[long_label.as_str()]).is_err());
    let exact_label = "y".repeat(MAX_ENUM_LABEL_BYTES);
    assert!(EnumDef::new(id, ObjectName::in_public("ok_len"), &[exact_label.as_str()]).is_ok());

    // ADD VALUE: Before first (0 then negative sort_order), After middle (midpoint), End, IF NOT EXISTS.
    let (next, changed) = def
        .add_value("urgent", EnumPlacement::Before("high".into()), false)
        .unwrap();
    assert!(changed);
    def = next;
    assert_eq!(def.labels[0].name, "urgent");
    assert_eq!(def.labels[0].sort_order, 0);

    let (next, changed) = def
        .add_value("blocker", EnumPlacement::Before("urgent".into()), false)
        .unwrap();
    assert!(changed);
    def = next;
    assert_eq!(def.labels[0].name, "blocker");
    assert_eq!(def.labels[0].sort_order, -ENUM_SORT_STEP);

    let (next, changed) = def
        .add_value("critical", EnumPlacement::After("high".into()), false)
        .unwrap();
    assert!(changed);
    def = next;
    let crit_ord = def.sort_order_of("critical").unwrap();
    assert!(crit_ord > def.sort_order_of("high").unwrap());
    assert!(crit_ord < def.sort_order_of("medium").unwrap());

    let (next, changed) = def.add_value("backlog", EnumPlacement::End, false).unwrap();
    assert!(changed);
    def = next;
    assert_eq!(def.labels.last().unwrap().name, "backlog");

    // Duplicate rejected without IF NOT EXISTS, no-op with IF NOT EXISTS.
    assert!(def.add_value("high", EnumPlacement::End, false).is_err());
    let (_, changed_dup) = def.add_value("high", EnumPlacement::End, true).unwrap();
    assert!(!changed_dup);
    // Missing anchor rejected.
    assert!(
        def.add_value("x", EnumPlacement::Before("missing".into()), false)
            .is_err()
    );

    // RENAME VALUE preserves sort_order; rejects missing old or duplicate new.
    let low_ord = def.sort_order_of("low").unwrap();
    def = def.rename_value("low", "trivial").unwrap();
    assert_eq!(def.sort_order_of("low"), None);
    assert_eq!(def.sort_order_of("trivial"), Some(low_ord));
    assert!(def.rename_value("missing", "z").is_err());
    assert!(def.rename_value("trivial", "high").is_err());

    // RENAME TYPE takes the canonical ObjectName.
    let qualified = EnumDef::new(
        id,
        ObjectName::new("billing", "status"),
        &["open", "closed"],
    )
    .unwrap();
    let renamed = qualified
        .renamed(ObjectName::new("billing", "state"))
        .unwrap();
    assert_eq!(renamed.name, ObjectName::new("billing", "state"));
    assert_eq!(renamed.schema_name(), "billing");
    assert_eq!(renamed.local_name(), "state");

    // pg_sort_order is strictly increasing finite f32.
    let pg_orders: Vec<f32> = def
        .labels
        .iter()
        .map(|l| EnumDef::pg_sort_order(l.sort_order))
        .collect();
    assert!(pg_orders.iter().all(|v| v.is_finite()));
    for w in pg_orders.windows(2) {
        assert!(w[0] < w[1], "pg_sort_order must be strictly increasing");
    }

    // 40-bisection exhaustion between adjacent labels returns an error cleanly.
    let mut tight = EnumDef::new(
        EnumTypeId::new(9),
        ObjectName::in_public("tight"),
        &["a", "b"],
    )
    .unwrap();
    for i in 0..40 {
        let (next, changed) = tight
            .add_value(&format!("m{i}"), EnumPlacement::Before("b".into()), false)
            .unwrap();
        assert!(changed);
        tight = next;
    }
    assert!(
        tight
            .add_value("overflow", EnumPlacement::Before("b".into()), false)
            .is_err()
    );

    // TableDef + ordered IndexDef accept DataType::Enum and DataType::Array(ArrayElemType::Enum).
    let enum_ty = DataType::Enum(id);
    let enum_arr_ty = DataType::Array(ArrayElemType::Enum(id));
    let mut td = items();
    td.columns[1] = col("prio", enum_ty, false);
    td.columns[2] = col("tags", enum_arr_ty, true);
    td.primary_key = vec![ColumnId::new(1), ColumnId::ZERO];
    assert_eq!(td.validate(), Ok(()));
    let idx = IndexDef {
        id: IndexId::new(1),
        name: "idx_prio".to_owned(),
        table: td.id,
        kind: IndexKind::ordered_plain(
            vec![ColumnId::new(1), ColumnId::new(2)],
            vec![false, true],
            false,
        ),
    };
    assert_eq!(idx.validate(&td), Ok(()));
}
