use super::{CreateIndex, Statement, Utility, parse_sql};

#[test]
fn parses_checkpoint_and_compact_statements() {
    assert_eq!(
        parse_sql("CHECKPOINT").unwrap(),
        Statement::Utility(Utility::Checkpoint)
    );
    assert_eq!(
        parse_sql("checkpoint;").unwrap(),
        Statement::Utility(Utility::Checkpoint)
    );
    assert_eq!(
        parse_sql("COMPACT TABLE items").unwrap(),
        Statement::Utility(Utility::CompactTable {
            table: rizzdb_core::ParsedObjectName::unqualified("items"),
        })
    );
    assert_eq!(
        parse_sql("compact items;").unwrap(),
        Statement::Utility(Utility::CompactTable {
            table: rizzdb_core::ParsedObjectName::unqualified("items"),
        })
    );
    assert_eq!(
        parse_sql(r#"COMPACT TABLE "my items""#).unwrap(),
        Statement::Utility(Utility::CompactTable {
            table: rizzdb_core::ParsedObjectName::unqualified("my items"),
        })
    );
    assert_eq!(
        parse_sql(r#"COMPACT "table""#).unwrap(),
        Statement::Utility(Utility::CompactTable {
            table: rizzdb_core::ParsedObjectName::unqualified("table"),
        })
    );

    assert!(parse_sql("CHECKPOINT now").is_err());
    assert!(parse_sql("COMPACT").is_err());
    assert!(parse_sql("COMPACT TABLE").is_err());
    assert!(parse_sql("COMPACT TABLE a b").is_err());

    // `checkpoint` and `compact` remain unreserved as column/table/alias identifiers (docs/internals/storage-and-wal.md).
    assert!(matches!(
        parse_sql("SELECT checkpoint, compact FROM checkpoint AS compact").unwrap(),
        Statement::Select(_)
    ));
}

#[test]
fn parses_fulltext_index_syntax_and_rejects_conflicts() {
    let using_fts =
        parse_sql("CREATE INDEX idx_fts ON products USING FULLTEXT (name, brand)").unwrap();
    let shorthand = parse_sql("CREATE FULLTEXT INDEX idx_fts ON products (name, brand)").unwrap();
    assert_eq!(using_fts, shorthand);
    assert!(matches!(
        using_fts,
        Statement::Utility(Utility::CreateIndex(CreateIndex {
            fulltext: true,
            bitmap: false,
            unique: false,
            if_not_exists: false,
            ..
        }))
    ));

    let using_fts_ine =
        parse_sql("CREATE INDEX IF NOT EXISTS idx_fts ON products USING FULLTEXT (name)").unwrap();
    let shorthand_ine =
        parse_sql("CREATE FULLTEXT INDEX IF NOT EXISTS idx_fts ON products (name)").unwrap();
    assert_eq!(using_fts_ine, shorthand_ine);

    assert!(parse_sql("CREATE FULLTEXT INDEX idx_bad ON products USING BITMAP (name)").is_err());
    assert!(parse_sql("CREATE FULLTEXT INDEX idx_bad ON products USING ORDERED (name)").is_err());
    assert!(parse_sql("CREATE UNIQUE INDEX idx_bad ON products USING FULLTEXT (name)").is_err());
    assert!(parse_sql("CREATE UNIQUE FULLTEXT INDEX idx_bad ON products (name)").is_err());
}

#[test]
#[allow(clippy::disallowed_methods)] // explicit 1 MiB thread stack guards debug frame size
fn max_expr_depth_fits_in_small_debug_stack() {
    let handle = std::thread::Builder::new()
        .name("parser-stack-guard".to_owned())
        .stack_size(1024 * 1024)
        .spawn(|| {
            let nested_expr = format!(
                "{}1{}",
                "(".repeat(crate::limits::MAX_EXPR_DEPTH - 1),
                ")".repeat(crate::limits::MAX_EXPR_DEPTH - 1),
            );
            assert!(super::parse_sql_expr(&nested_expr).is_ok());

            let nested_select = format!(
                "SELECT {}1{}",
                "(".repeat(crate::limits::MAX_EXPR_DEPTH - 2),
                ")".repeat(crate::limits::MAX_EXPR_DEPTH - 2),
            );
            assert!(parse_sql(&nested_select).is_ok());

            let too_deep = format!(
                "SELECT {}1{}",
                "(".repeat(crate::limits::MAX_EXPR_DEPTH),
                ")".repeat(crate::limits::MAX_EXPR_DEPTH),
            );
            assert!(parse_sql(&too_deep).is_err());
        })
        .expect("spawn bounded-stack parser thread");
    handle
        .join()
        .expect("parser thread must not overflow 1 MiB stack");
}

#[test]
fn nested_is_true_between_in_and_any_do_not_blow_up_ast() {
    // 1. Nested `IS TRUE` depth 28 (would have been 2^28 nodes with lhs cloning).
    let mut s = "true".to_owned();
    for _ in 0..28 {
        s = format!("({s} IS TRUE)");
    }
    assert!(parse_sql(&format!("SELECT {s}")).is_ok());

    // 2. Nested `BETWEEN`, `IN (...)`, and `= ANY(ARRAY[...])` depth 24.
    let mut b = "1".to_owned();
    for _ in 0..24 {
        b = format!("({b} BETWEEN 0 AND 2)");
    }
    assert!(parse_sql(&format!("SELECT {b}")).is_ok());

    let mut in_expr = "1".to_owned();
    for _ in 0..24 {
        in_expr = format!("({in_expr} IN (1, 2, 3))");
    }
    assert!(parse_sql(&format!("SELECT {in_expr}")).is_ok());

    let mut any_expr = "1".to_owned();
    for _ in 0..24 {
        any_expr = format!("({any_expr} = ANY(ARRAY[1, 2, 3]))");
    }
    assert!(parse_sql(&format!("SELECT {any_expr}")).is_ok());

    // 3. Leaf columns still expand to Cmp/And/Or for index pushdown.
    let Statement::Select(sel) = parse_sql("SELECT * FROM t WHERE a BETWEEN 1 AND 10").unwrap()
    else {
        panic!("expected select");
    };
    assert!(matches!(sel.filter, Some(super::SqlExpr::And(_, _))));

    let Statement::Select(sel) = parse_sql("SELECT * FROM t WHERE a IN (1, 2, 3)").unwrap() else {
        panic!("expected select");
    };
    assert!(matches!(sel.filter, Some(super::SqlExpr::Or(_, _))));

    // 4. Exceeding MAX_AST_NODES returns a clean error instead of unbounded allocation.
    let mut big_or = String::from("SELECT * FROM t WHERE 1 = 1");
    for _ in 0..(crate::limits::MAX_AST_NODES / 2 + 100) {
        big_or.push_str(" OR 1 = 1");
    }
    let err = parse_sql(&big_or).unwrap_err();
    assert!(
        err.to_string().contains("maximum complexity"),
        "unexpected error: {err}"
    );

    // 5. Exceeding MAX_TOKENS is rejected cleanly in the lexer before allocating a huge Vec.
    let too_many_tokens = "(".repeat(crate::limits::MAX_TOKENS + 16);
    let err = parse_sql(&too_many_tokens).unwrap_err();
    assert!(
        err.to_string().contains("maximum token limit"),
        "unexpected error: {err}"
    );
}

#[test]
fn bulk_insert_values_flat_literals_and_limits() {
    // 1. 5,000 rows x 16 flat scalar columns (80,000 cells, ~175k tokens) parses cleanly
    // without exhausting Limit::AstNodes, preserving exact literal/decimal/default ASTs.
    let mut bulk = String::from("INSERT INTO facts VALUES ");
    for i in 0..5_000 {
        if i > 0 {
            bulk.push_str(", ");
        }
        bulk.push_str(&format!(
                "({i}, -1, 100, 3, 1700000000, 42000, 5, 0.25, true, 'paid', 'tag-1', 'lbl', NULL, -9.5, DEFAULT, $1)"
            ));
    }
    let Statement::Insert {
        source: super::InsertSource::Values(rows),
        ..
    } = parse_sql(&bulk).expect("5000x16 flat INSERT VALUES must parse")
    else {
        panic!("expected INSERT VALUES");
    };
    assert_eq!(rows.len(), 5_000);
    assert_eq!(rows[0].len(), 16);
    assert!(matches!(
        rows[0][0],
        super::InsertValue::Expr(super::SqlExpr::Literal(rizzdb_core::Value::Int32(0)))
    ));
    assert!(matches!(
        rows[0][1],
        super::InsertValue::Expr(super::SqlExpr::Literal(rizzdb_core::Value::Int32(-1)))
    ));
    assert!(matches!(rows[0][7], super::InsertValue::DecimalText(_)));
    assert!(matches!(
        rows[0][12],
        super::InsertValue::Expr(super::SqlExpr::Literal(rizzdb_core::Value::Null))
    ));
    assert!(matches!(rows[0][13], super::InsertValue::DecimalText(ref s) if s == "-9.5"));
    assert!(matches!(rows[0][14], super::InsertValue::Default));
    assert!(matches!(
        rows[0][15],
        super::InsertValue::Expr(super::SqlExpr::Param(1))
    ));

    // 2. Compound expressions inside VALUES still count toward Limit::AstNodes.
    let mut complex = String::from("INSERT INTO t VALUES ");
    for i in 0..(crate::limits::MAX_AST_NODES / 4 + 100) {
        if i > 0 {
            complex.push_str(", ");
        }
        complex.push_str("(1 + 2)");
    }
    let err = parse_sql(&complex).unwrap_err();
    assert!(
        err.to_string().contains("maximum complexity"),
        "unexpected error: {err}"
    );

    // 3. VALUES rows exceeding Limit::Columns fail cleanly.
    let wide_row = vec!["1"; crate::limits::MAX_COLUMNS + 1].join(", ");
    let err = parse_sql(&format!("INSERT INTO t VALUES ({wide_row})")).unwrap_err();
    assert!(
        err.to_string().contains("maximum column limit"),
        "unexpected error: {err}"
    );
}

#[test]
fn dot_edge_decimals_values_subqueries_and_join_using_parse() {
    let toks: Vec<_> = crate::lexer::tokenize_spanned(".5 1. .5e2 1.e-2")
        .expect("dot-edge decimals lex")
        .into_iter()
        .map(|(t, _, _)| t)
        .collect();
    assert_eq!(
        toks,
        vec![
            crate::lexer::Token::Decimal("0.5".to_owned()),
            crate::lexer::Token::Decimal("1".to_owned()),
            crate::lexer::Token::Decimal("0.5e2".to_owned()),
            crate::lexer::Token::Decimal("1e-2".to_owned()),
        ]
    );
    assert!(crate::lexer::tokenize_spanned("1.abc").is_err());
    assert!(crate::lexer::tokenize_spanned(".5abc").is_err());

    // `(VALUES ...)` subqueries in scalar, IN, ANY, and ALL positions.
    assert!(parse_sql("SELECT (VALUES (1))").is_ok());
    assert!(parse_sql("SELECT 1 IN (VALUES (1), (2))").is_ok());
    assert!(parse_sql("SELECT 1 = ANY (VALUES (1), (2))").is_ok());
    assert!(parse_sql("SELECT 1 <> ALL (VALUES (2), (3))").is_ok());

    // `JOIN ... USING (...)` parsing and invalid combinations.
    let Statement::Select(sel) =
        parse_sql("SELECT * FROM a FULL JOIN b USING (k2, k1)").expect("FULL JOIN USING parses")
    else {
        panic!("expected SELECT");
    };
    assert_eq!(sel.joins.len(), 1);
    assert_eq!(sel.joins[0].kind, crate::JoinKind::Full);
    assert!(!sel.joins[0].natural);
    assert_eq!(sel.joins[0].using, vec!["k2".to_owned(), "k1".to_owned()]);
    assert!(sel.joins[0].on.is_none());

    assert!(parse_sql("SELECT * FROM a NATURAL JOIN b USING (k1)").is_err());
    assert!(parse_sql("SELECT * FROM a CROSS JOIN b USING (k1)").is_err());
    assert!(parse_sql("SELECT * FROM a JOIN b USING ()").is_err());
}

#[test]
fn in_value_set_eval_in_tz_honors_session_timezone_and_three_valued_nulls() {
    use rizzdb_core::{DataType, Date, TimeZone, TimestampMicros, Value};

    let utc = TimeZone::Utc;
    let ny = TimeZone::parse("America/New_York").expect("NY tz");
    let tokyo = TimeZone::parse("Asia/Tokyo").expect("Tokyo tz");

    let d_jan1 = Value::Date(Date::parse("2024-01-01").expect("date"));
    let d_mar11 = Value::Date(Date::parse("2024-03-11").expect("dst date"));
    let d_jun15 = Value::Date(Date::parse("2024-06-15").expect("date"));
    let ts_jan1 = Value::Timestamp(TimestampMicros::parse("2024-01-01 00:00:00").expect("ts"));
    let ts_mar11 = Value::Timestamp(TimestampMicros::parse("2024-03-11 00:00:00").expect("ts"));

    let tz_utc_jan1 =
        Value::Timestamptz(TimestampMicros::parse_pg_tz("2024-01-01 00:00:00+00").expect("tz"));
    let tz_ny_jan1 =
        Value::Timestamptz(TimestampMicros::parse_pg_tz("2024-01-01 05:00:00+00").expect("tz"));
    let tz_ny_mar11 =
        Value::Timestamptz(TimestampMicros::parse_pg_tz("2024-03-11 04:00:00+00").expect("tz"));
    let tz_jst_jan1 =
        Value::Timestamptz(TimestampMicros::parse_pg_tz("2023-12-31 15:00:00+00").expect("tz"));

    // 1. Timestamptz set containing NY EST + EDT midnights (plus Tokyo midnight).
    let mut tz_set = super::InValueSet::new(Some(DataType::Timestamptz));
    tz_set.insert(tz_ny_jan1.clone());
    tz_set.insert(tz_ny_mar11.clone());

    // Under NY (EST & DST EDT), Date and Timestamp match; under UTC and Tokyo they do not.
    for lv in [&d_jan1, &d_mar11, &ts_jan1, &ts_mar11] {
        assert_eq!(
            tz_set.eval_in_tz(lv, false, &ny).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            tz_set.eval_in_tz(lv, true, &ny).unwrap(),
            Value::Bool(false)
        );
        assert_eq!(
            tz_set.eval_in_tz(lv, false, &utc).unwrap(),
            Value::Bool(false)
        );
        assert_eq!(
            tz_set.eval_in_tz(lv, true, &utc).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            tz_set.eval_in_tz(lv, false, &tokyo).unwrap(),
            Value::Bool(false)
        );
        assert_eq!(
            tz_set.eval_in_tz(lv, true, &tokyo).unwrap(),
            Value::Bool(true)
        );
    }
    assert_eq!(
        tz_set.eval_in_tz(&d_jun15, false, &ny).unwrap(),
        Value::Bool(false)
    );
    assert_eq!(
        tz_set.eval_in_tz(&d_jun15, true, &ny).unwrap(),
        Value::Bool(true)
    );

    // 2. Tokyo-midnight set: matches only in Asia/Tokyo, not UTC or NY.
    let mut jst_set = super::InValueSet::new(Some(DataType::Timestamptz));
    jst_set.insert(tz_jst_jan1.clone());
    assert_eq!(
        jst_set.eval_in_tz(&d_jan1, false, &tokyo).unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        jst_set.eval_in_tz(&d_jan1, true, &tokyo).unwrap(),
        Value::Bool(false)
    );
    assert_eq!(
        jst_set.eval_in_tz(&d_jan1, false, &utc).unwrap(),
        Value::Bool(false)
    );
    assert_eq!(
        jst_set.eval_in_tz(&d_jan1, false, &ny).unwrap(),
        Value::Bool(false)
    );

    // 3. Reverse direction: Timestamptz IN Date set (catches UTC-midnight false positives).
    let mut date_set = super::InValueSet::new(Some(DataType::Date));
    date_set.insert(d_jan1.clone());
    assert_eq!(
        date_set.eval_in_tz(&tz_utc_jan1, false, &utc).unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        date_set.eval_in_tz(&tz_utc_jan1, false, &ny).unwrap(),
        Value::Bool(false)
    );
    assert_eq!(
        date_set.eval_in_tz(&tz_utc_jan1, false, &tokyo).unwrap(),
        Value::Bool(false)
    );
    assert_eq!(
        date_set.eval_in_tz(&tz_ny_jan1, false, &ny).unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        date_set.eval_in_tz(&tz_jst_jan1, false, &tokyo).unwrap(),
        Value::Bool(true)
    );

    // 4. 3VL NULL semantics with non-UTC TZ.
    tz_set.insert(Value::Null);
    assert_eq!(
        tz_set.eval_in_tz(&d_jan1, false, &ny).unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        tz_set.eval_in_tz(&d_jan1, true, &ny).unwrap(),
        Value::Bool(false)
    );
    assert_eq!(
        tz_set.eval_in_tz(&d_jun15, false, &ny).unwrap(),
        Value::Null
    );
    assert_eq!(tz_set.eval_in_tz(&d_jun15, true, &ny).unwrap(), Value::Null);
    assert_eq!(
        tz_set.eval_in_tz(&d_jan1, false, &utc).unwrap(),
        Value::Null
    );
    assert_eq!(tz_set.eval_in_tz(&d_jan1, true, &utc).unwrap(), Value::Null);
    assert_eq!(
        tz_set.eval_in_tz(&Value::Null, false, &ny).unwrap(),
        Value::Null
    );
    assert_eq!(
        tz_set.eval_in_tz(&Value::Null, true, &ny).unwrap(),
        Value::Null
    );

    // 5. Empty set and NULL-only set.
    let empty_set = super::InValueSet::new(Some(DataType::Timestamptz));
    assert_eq!(
        empty_set.eval_in_tz(&d_jan1, false, &ny).unwrap(),
        Value::Bool(false)
    );
    assert_eq!(
        empty_set.eval_in_tz(&d_jan1, true, &ny).unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        empty_set.eval_in_tz(&Value::Null, false, &ny).unwrap(),
        Value::Bool(false)
    );
    assert_eq!(
        empty_set.eval_in_tz(&Value::Null, true, &ny).unwrap(),
        Value::Bool(true)
    );

    let mut null_only = super::InValueSet::new(Some(DataType::Timestamptz));
    null_only.insert(Value::Null);
    assert_eq!(
        null_only.eval_in_tz(&d_jan1, false, &ny).unwrap(),
        Value::Null
    );
    assert_eq!(
        null_only.eval_in_tz(&d_jan1, true, &ny).unwrap(),
        Value::Null
    );
}
