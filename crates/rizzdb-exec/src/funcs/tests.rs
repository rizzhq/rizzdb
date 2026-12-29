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
                Err(Error::QueryCancelled {
                    kind: rizzdb_core::CancelKind::UserRequest,
                    reason: "test".into(),
                })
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
