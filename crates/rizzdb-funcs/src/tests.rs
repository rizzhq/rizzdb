use super::*;

use rizzdb_core::ctx::Unmetered;

#[test]
fn the_function_list_is_what_the_dispatch_knows() {
    let rc = Unmetered { micros: 0 };
    assert!(SCALAR_FUNCTIONS.windows(2).all(|w| w[0] < w[1]));
    for name in SCALAR_FUNCTIONS {
        if let Err(Error::InvalidQuery { message, .. }) = eval_scalar(name, &[], &rc) {
            assert!(!message.starts_with("unknown scalar function"), "{name}");
        }
    }
    assert!(matches!(
        eval_scalar("NO_SUCH_FUNCTION", &[], &rc),
        Err(Error::InvalidQuery { message, .. }) if message.starts_with("unknown scalar function")
    ));
}

#[test]
fn left_right_utf8_and_array_funcs_pre_reserve_and_cancel() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct TightRes {
        budget: usize,
        used: AtomicUsize,
        cancelled: AtomicBool,
    }
    impl Resources for TightRes {
        fn check_cancel(&self) -> Result<()> {
            if self.cancelled.load(Ordering::Relaxed) {
                Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest))
            } else {
                Ok(())
            }
        }
        fn reserve(&self, bytes: usize) -> Result<()> {
            let prev = self.used.fetch_add(bytes, Ordering::Relaxed);
            if prev.saturating_add(bytes) > self.budget {
                self.used.fetch_sub(bytes, Ordering::Relaxed);
                return Err(Error::MemoryBudgetExceeded {
                    used: prev + bytes,
                    budget: self.budget,
                });
            }
            Ok(())
        }
        fn release(&self, bytes: usize) {
            self.used.fetch_sub(bytes, Ordering::Relaxed);
        }
        fn metered(&self) -> bool {
            true
        }
        fn statement_micros(&self) -> i64 {
            0
        }
    }

    let rc = Unmetered { micros: 0 };
    let s = Value::text("héllo🌍!");
    assert_eq!(
        eval_scalar("LEFT", &[s.clone(), Value::Int64(2)], &rc).unwrap(),
        Value::text("hé")
    );
    assert_eq!(
        eval_scalar("LEFT", &[s.clone(), Value::Int64(-2)], &rc).unwrap(),
        Value::text("héllo")
    );
    assert_eq!(
        eval_scalar("LEFT", &[s.clone(), Value::Int64(0)], &rc).unwrap(),
        Value::text("")
    );
    assert_eq!(
        eval_scalar("RIGHT", &[s.clone(), Value::Int64(2)], &rc).unwrap(),
        Value::text("🌍!")
    );
    assert_eq!(
        eval_scalar("RIGHT", &[s.clone(), Value::Int64(-2)], &rc).unwrap(),
        Value::text("llo🌍!")
    );
    assert_eq!(
        eval_scalar("RIGHT", &[s.clone(), Value::Int64(99)], &rc).unwrap(),
        s
    );

    let big_str = Value::text(&"a,".repeat(256));
    let arr_val =
        eval_scalar("STRING_TO_ARRAY", &[big_str.clone(), Value::text(",")], &rc).unwrap();
    let tight = TightRes {
        budget: 128,
        used: AtomicUsize::new(0),
        cancelled: AtomicBool::new(false),
    };
    assert!(matches!(
        eval_scalar("STRING_TO_ARRAY", &[big_str, Value::text(",")], &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight.used.load(Ordering::Relaxed), 0);
    assert!(matches!(
        eval_scalar(
            "ARRAY_TO_STRING",
            &[arr_val.clone(), Value::text("-")],
            &tight
        ),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight.used.load(Ordering::Relaxed), 0);
    assert!(matches!(
        eval_scalar("ARRAY_APPEND", &[arr_val.clone(), Value::text("z")], &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight.used.load(Ordering::Relaxed), 0);
    assert!(matches!(
        eval_scalar(
            "ARRAY_PREPEND",
            &[Value::text("z"), arr_val.clone()],
            &tight
        ),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight.used.load(Ordering::Relaxed), 0);
    assert!(matches!(
        eval_scalar("ARRAY_CAT", &[arr_val.clone(), arr_val.clone()], &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight.used.load(Ordering::Relaxed), 0);

    let cancelled = TightRes {
        budget: 1 << 20,
        used: AtomicUsize::new(0),
        cancelled: AtomicBool::new(true),
    };
    assert!(matches!(
        eval_scalar("ARRAY_CAT", &[arr_val.clone(), arr_val], &cancelled),
        Err(Error::QueryCancelled { .. })
    ));
}

#[test]
fn pure_infallible_scalars_match_registry_and_never_error_on_typed_inputs() {
    let rc = Unmetered { micros: 0 };
    assert!(
        PURE_INFALLIBLE_SCALARS.windows(2).all(|w| w[0] < w[1]),
        "PURE_INFALLIBLE_SCALARS must stay sorted"
    );
    for &name in &PURE_INFALLIBLE_SCALARS {
        assert!(
            name == "COALESCE" || is_scalar(name),
            "{name} in PURE_INFALLIBLE_SCALARS is missing from SCALAR_FUNCTIONS"
        );
    }

    // Verify each classified signature returns Ok on edge-case typed values (including NULL),
    // and rejects mismatched/unknown argument types.
    for &name in &["LENGTH", "OCTET_LENGTH"] {
        assert!(is_pure_infallible_call(name, &[Some(DataType::Text)]));
        assert!(is_pure_infallible_call(name, &[Some(DataType::Bytes)]));
        assert!(!is_pure_infallible_call(name, &[Some(DataType::Int64)]));
        assert!(!is_pure_infallible_call(name, &[]));
        for v in [
            Value::Null,
            Value::text(""),
            Value::text("héllo🌍"),
            Value::Bytes(vec![].into()),
            Value::Bytes(vec![1, 2, 3].into()),
        ] {
            eval_scalar(name, &[v], &rc).unwrap_or_else(|e| panic!("{name} failed: {e}"));
        }
    }
    for &name in &["CHAR_LENGTH", "CHARACTER_LENGTH"] {
        assert!(is_pure_infallible_call(name, &[Some(DataType::Text)]));
        assert!(!is_pure_infallible_call(name, &[Some(DataType::Bytes)]));
        for v in [Value::Null, Value::text(""), Value::text("héllo🌍")] {
            eval_scalar(name, &[v], &rc).unwrap_or_else(|e| panic!("{name} failed: {e}"));
        }
    }
    for &name in &["NULLIF", "IS_DISTINCT_FROM", "IS_NOT_DISTINCT_FROM"] {
        assert!(is_pure_infallible_call(
            name,
            &[Some(DataType::Int64), Some(DataType::Int64)]
        ));
        assert!(!is_pure_infallible_call(
            name,
            &[Some(DataType::Int64), Some(DataType::Text)]
        ));
        assert!(!is_pure_infallible_call(
            name,
            &[Some(DataType::Json), Some(DataType::Json)]
        ));
        for (a, b) in [
            (Value::Null, Value::Null),
            (Value::Null, Value::Int64(1)),
            (Value::Int64(i64::MIN), Value::Int64(i64::MAX)),
            (Value::text("a"), Value::text("a")),
        ] {
            eval_scalar(name, &[a, b], &rc).unwrap_or_else(|e| panic!("{name} failed: {e}"));
        }
    }
    for &name in &[
        "PG_IS_TRUE",
        "PG_IS_NOT_TRUE",
        "PG_IS_FALSE",
        "PG_IS_NOT_FALSE",
        "PG_IS_UNKNOWN",
        "PG_IS_NOT_UNKNOWN",
    ] {
        assert!(is_pure_infallible_call(name, &[Some(DataType::Bool)]));
        assert!(!is_pure_infallible_call(name, &[Some(DataType::Int64)]));
        for v in [Value::Null, Value::Bool(true), Value::Bool(false)] {
            eval_scalar(name, &[v], &rc).unwrap_or_else(|e| panic!("{name} failed: {e}"));
        }
    }
    assert!(is_pure_infallible_call(
        "COALESCE",
        &[Some(DataType::Int64)]
    ));
    assert!(!is_pure_infallible_call("COALESCE", &[]));
    assert!(!is_pure_infallible_call(
        "PG_LIKE_ESCAPE",
        &[
            Some(DataType::Text),
            Some(DataType::Text),
            Some(DataType::Text)
        ]
    ));
    assert!(!is_pure_infallible_call("SQRT", &[Some(DataType::Float64)]));
}

#[test]
fn jsonb_cancellable_ops_and_build_depth_limit() {
    use rizzdb_core::Json;
    use rizzdb_core::array_val::ArrayVal;
    use rizzdb_core::json::MAX_JSON_NESTING_DEPTH;
    use rizzdb_core::types::ArrayElemType;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct CancelAfter {
        limit: u64,
        polls: AtomicU64,
    }

    impl Resources for CancelAfter {
        fn check_cancel(&self) -> Result<()> {
            let n = self.polls.fetch_add(1, Ordering::Relaxed) + 1;
            if n > self.limit {
                Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest))
            } else {
                Ok(())
            }
        }
        fn reserve(&self, _bytes: usize) -> Result<()> {
            Ok(())
        }
        fn release(&self, _bytes: usize) {}
        fn metered(&self) -> bool {
            false
        }
        fn statement_micros(&self) -> i64 {
            0
        }
    }

    let nested_obj = |d: usize| {
        let mut s = String::new();
        for _ in 0..d {
            s.push_str(r#"{"a":"#);
        }
        s.push('1');
        for _ in 0..d {
            s.push('}');
        }
        Value::Json(Json::parse(&s).unwrap())
    };

    // Wide JSON object and missing text[] keys force >256 comparisons so mid-op polling triggers.
    let mut obj = String::from("{");
    for i in 0..600 {
        if i > 0 {
            obj.push(',');
        }
        obj.push_str(&format!(r#""k{i}":1"#));
    }
    obj.push('}');
    let j_obj = Value::Json(Json::parse(&obj).unwrap());
    let key_vals: Vec<Value> = (0..600).map(|i| Value::text(&format!("m{i}"))).collect();
    let keys_arr = Value::Array(ArrayVal::from_1d(ArrayElemType::Text, &key_vals).unwrap());

    let mut h_inner = String::from("[");
    let mut n_inner = String::from("[");
    for i in 0..24 {
        if i > 0 {
            h_inner.push(',');
            n_inner.push(',');
        }
        h_inner.push('2');
        n_inner.push('1');
    }
    let h_bad = format!("{h_inner},1,3]");
    let h_ok = format!("{h_inner},1,9]");
    let n_sub = format!("{n_inner},9]");
    let mut h = String::from("[");
    let mut n = String::from("[");
    for i in 0..20 {
        if i > 0 {
            h.push(',');
            n.push(',');
        }
        h.push_str(if i == 19 { &h_ok } else { &h_bad });
        n.push_str(&n_sub);
    }
    h.push(']');
    n.push(']');
    let j_h = Value::Json(Json::parse(&h).unwrap());
    let j_n = Value::Json(Json::parse(&n).unwrap());

    for (func, args) in [
        ("JSONB_CONTAINS", vec![j_h.clone(), j_n.clone()]),
        ("JSONB_CONTAINED", vec![j_n, j_h]),
        ("JSONB_EXISTS_ANY", vec![j_obj.clone(), keys_arr.clone()]),
        (
            "JSONB_EXISTS_ALL",
            vec![
                j_obj.clone(),
                Value::Array(
                    ArrayVal::from_1d(
                        ArrayElemType::Text,
                        &(0..600)
                            .map(|i| Value::text(&format!("k{i}")))
                            .collect::<Vec<_>>(),
                    )
                    .unwrap(),
                ),
            ],
        ),
        ("JSONB_DELETE_ARRAY", vec![j_obj, keys_arr]),
    ] {
        let rc = CancelAfter {
            limit: 4,
            polls: AtomicU64::new(0),
        };
        assert!(
            matches!(
                eval_scalar(func, &args, &rc),
                Err(Error::QueryCancelled { .. })
            ),
            "{func} should propagate QueryCancelled mid-evaluation"
        );
    }

    let rc = Unmetered { micros: 0 };
    let d126 = nested_obj(MAX_JSON_NESTING_DEPTH - 1);
    let d127 = nested_obj(MAX_JSON_NESTING_DEPTH);

    assert!(eval_scalar("JSONB_BUILD_OBJECT", &[Value::text("k"), d126.clone()], &rc).is_ok());
    assert!(matches!(
        eval_scalar("JSONB_BUILD_OBJECT", &[Value::text("k"), d127.clone()], &rc),
        Err(Error::InvalidJson { .. })
    ));
    assert!(eval_scalar("JSONB_BUILD_ARRAY", std::slice::from_ref(&d126), &rc).is_ok());
    assert!(matches!(
        eval_scalar("JSONB_BUILD_ARRAY", std::slice::from_ref(&d127), &rc),
        Err(Error::InvalidJson { .. })
    ));
    let arr126 = Value::Array(ArrayVal::from_1d(ArrayElemType::Json, &[d126]).unwrap());
    let arr127 = Value::Array(ArrayVal::from_1d(ArrayElemType::Json, &[d127]).unwrap());
    assert!(eval_scalar("TO_JSONB", &[arr126], &rc).is_ok());
    assert!(matches!(
        eval_scalar("TO_JSONB", &[arr127], &rc),
        Err(Error::InvalidJson { .. })
    ));
}
