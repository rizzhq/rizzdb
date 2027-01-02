use super::*;

use rizzdb_core::ctx::Unmetered;

#[test]
fn the_function_list_is_what_the_dispatch_knows() {
    let rc = Unmetered { micros: 0 };
    assert!(
        BuiltinScalarOp::ALL
            .windows(2)
            .all(|w| w[0].as_str() < w[1].as_str())
    );
    for &op in BuiltinScalarOp::ALL {
        if !op.is_eval_scalar() {
            continue;
        }
        let name = op.as_str();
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
        fn time_zone(&self) -> &rizzdb_core::TimeZone {
            &rizzdb_core::TimeZone::UTC
        }
        fn is_read_only(&self) -> bool {
            false
        }
        fn enum_def(
            &self,
            _id: rizzdb_core::EnumTypeId,
        ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
            None
        }
        fn random_u64(&self) -> u64 {
            rizzdb_core::ctx::default_random_u64()
        }
        fn hash_seed(&self) -> (u64, u64) {
            (0, 0)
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
    for &op in BuiltinScalarOp::ALL {
        if op.is_pure_infallible(&[ArgType::Known(DataType::Text)])
            || op.is_pure_infallible(&[ArgType::Known(DataType::Bool)])
            || op.is_pure_infallible(&[
                ArgType::Known(DataType::Int64),
                ArgType::Known(DataType::Int64),
            ])
        {
            assert!(
                op == BuiltinScalarOp::Coalesce || is_scalar(op.as_str()),
                "{op:?} marked pure infallible is missing from eval_scalar"
            );
        }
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
        fn time_zone(&self) -> &rizzdb_core::TimeZone {
            &rizzdb_core::TimeZone::UTC
        }
        fn is_read_only(&self) -> bool {
            false
        }
        fn enum_def(
            &self,
            _id: rizzdb_core::EnumTypeId,
        ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
            None
        }
        fn random_u64(&self) -> u64 {
            rizzdb_core::ctx::default_random_u64()
        }
        fn hash_seed(&self) -> (u64, u64) {
            (0, 0)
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

struct TrackedResInner {
    budget: usize,
    used: std::sync::atomic::AtomicUsize,
}

impl Resources for TrackedResInner {
    fn check_cancel(&self) -> Result<()> {
        Ok(())
    }
    fn reserve(&self, bytes: usize) -> Result<()> {
        let prev = self
            .used
            .fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
        if prev.saturating_add(bytes) > self.budget {
            self.used
                .fetch_sub(bytes, std::sync::atomic::Ordering::Relaxed);
            return Err(Error::MemoryBudgetExceeded {
                used: prev.saturating_add(bytes),
                budget: self.budget,
            });
        }
        Ok(())
    }
    fn release(&self, bytes: usize) {
        self.used
            .fetch_sub(bytes, std::sync::atomic::Ordering::Relaxed);
    }
    fn metered(&self) -> bool {
        true
    }
    fn statement_micros(&self) -> i64 {
        0
    }
    fn time_zone(&self) -> &rizzdb_core::TimeZone {
        &rizzdb_core::TimeZone::UTC
    }
    fn is_read_only(&self) -> bool {
        false
    }
    fn enum_def(
        &self,
        _id: rizzdb_core::EnumTypeId,
    ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
        None
    }
    fn random_u64(&self) -> u64 {
        rizzdb_core::ctx::default_random_u64()
    }
    fn hash_seed(&self) -> (u64, u64) {
        (0, 0)
    }
}

struct TrackedRes(std::sync::Arc<TrackedResInner>);

impl TrackedRes {
    fn new(budget: usize) -> Self {
        Self(std::sync::Arc::new(TrackedResInner {
            budget,
            used: std::sync::atomic::AtomicUsize::new(0),
        }))
    }

    fn used(&self) -> usize {
        self.0.used.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl Resources for TrackedRes {
    fn check_cancel(&self) -> Result<()> {
        self.0.check_cancel()
    }
    fn reserve(&self, bytes: usize) -> Result<()> {
        self.0.reserve(bytes)
    }
    fn release(&self, bytes: usize) {
        self.0.release(bytes)
    }
    fn metered(&self) -> bool {
        true
    }
    fn statement_micros(&self) -> i64 {
        0
    }
    fn statement(&self) -> rizzdb_core::ctx::SharedResources {
        let arc: std::sync::Arc<TrackedResInner> = std::sync::Arc::clone(&self.0);
        rizzdb_core::ctx::SharedResources::new(arc)
    }
    fn time_zone(&self) -> &rizzdb_core::TimeZone {
        &rizzdb_core::TimeZone::UTC
    }
    fn is_read_only(&self) -> bool {
        false
    }
    fn enum_def(
        &self,
        _id: rizzdb_core::EnumTypeId,
    ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
        None
    }
    fn random_u64(&self) -> u64 {
        rizzdb_core::ctx::default_random_u64()
    }
    fn hash_seed(&self) -> (u64, u64) {
        (0, 0)
    }
}

#[test]
fn array_contains_parity_hash_fast_path_and_cancellation() {
    use rizzdb_core::EnumVal;
    use rizzdb_core::array_val::ArrayVal;
    use rizzdb_core::ids::EnumTypeId;
    use rizzdb_core::types::{ArrayElemType, Decimal};
    use std::sync::atomic::{AtomicU64, Ordering};

    let rc = Unmetered { micros: 0 };
    let i32_arr =
        |vals: Vec<Value>| Value::Array(ArrayVal::from_1d(ArrayElemType::Int32, &vals).unwrap());
    let f64_arr =
        |vals: Vec<Value>| Value::Array(ArrayVal::from_1d(ArrayElemType::Float64, &vals).unwrap());
    let txt_arr =
        |vals: Vec<Value>| Value::Array(ArrayVal::from_1d(ArrayElemType::Text, &vals).unwrap());
    let dec_arr = |vals: Vec<Value>| {
        Value::Array(
            ArrayVal::from_1d(
                ArrayElemType::Decimal {
                    precision: 20,
                    scale: 4,
                },
                &vals,
            )
            .unwrap(),
        )
    };

    // Small and large (TrackedHashSet) paths match on hits, misses, empty, and NULLs.
    for (h_len, n_len) in [(8usize, 4usize), (64usize, 20usize)] {
        let h_vals: Vec<Value> = (0..h_len as i32).map(Value::Int32).collect();
        let n_hit: Vec<Value> = (0..n_len as i32).map(Value::Int32).collect();
        let mut n_miss = n_hit.clone();
        n_miss[n_len - 1] = Value::Int32(9999);
        let mut n_null = n_hit.clone();
        n_null[n_len - 1] = Value::Null;
        let mut h_with_null = h_vals.clone();
        h_with_null.push(Value::Null);

        let h = i32_arr(h_vals);
        let hn = i32_arr(h_with_null);
        let nh = i32_arr(n_hit);
        let nm = i32_arr(n_miss);
        let nn = i32_arr(n_null);
        let empty = i32_arr(vec![]);

        assert_eq!(
            eval_scalar("ARRAY_CONTAINS", &[h.clone(), nh.clone()], &rc).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            eval_scalar("ARRAY_CONTAINED", &[nh.clone(), h.clone()], &rc).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            eval_scalar("ARRAY_CONTAINS", &[h.clone(), nm], &rc).unwrap(),
            Value::Bool(false)
        );
        assert_eq!(
            eval_scalar("ARRAY_CONTAINS", &[h.clone(), nn.clone()], &rc).unwrap(),
            Value::Bool(false)
        );
        assert_eq!(
            eval_scalar("ARRAY_CONTAINS", &[hn.clone(), nn], &rc).unwrap(),
            Value::Bool(false)
        );
        assert_eq!(
            eval_scalar("ARRAY_CONTAINS", &[hn, nh.clone()], &rc).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            eval_scalar("ARRAY_CONTAINS", &[h, empty.clone()], &rc).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            eval_scalar("ARRAY_CONTAINS", &[empty, nh], &rc).unwrap(),
            Value::Bool(false)
        );

        // NaN == NaN and -0.0 == 0.0.
        let mut fh: Vec<Value> = (0..h_len).map(|i| Value::float(i as f64)).collect();
        fh[0] = Value::float(-0.0);
        fh[1] = Value::float(f64::NAN);
        let mut fn_vals: Vec<Value> = (0..n_len).map(|i| Value::float(i as f64)).collect();
        fn_vals[0] = Value::float(0.0);
        fn_vals[1] = Value::float(f64::NAN);
        assert_eq!(
            eval_scalar("ARRAY_CONTAINS", &[f64_arr(fh), f64_arr(fn_vals)], &rc).unwrap(),
            Value::Bool(true)
        );

        // Cross-type Int32[] vs Float64[] and Int32[] vs Decimal[].
        let ih = i32_arr((0..h_len as i32).map(Value::Int32).collect());
        let fn_int = f64_arr((0..n_len).map(|i| Value::float(i as f64)).collect());
        let dn_int = dec_arr(
            (0..n_len as i128)
                .map(|i| Value::from_decimal(Decimal::new(i * 100, 2).unwrap()))
                .collect(),
        );
        assert_eq!(
            eval_scalar("ARRAY_CONTAINS", &[ih.clone(), fn_int], &rc).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            eval_scalar("ARRAY_CONTAINS", &[ih.clone(), dn_int], &rc).unwrap(),
            Value::Bool(true)
        );

        // Incompatible types (and [1, NULL] vs ['a', NULL]) must still raise UndefinedFunction.
        let th = txt_arr((0..h_len).map(|i| Value::text(&format!("s{i}"))).collect());
        let mut in_null: Vec<Value> = (0..n_len as i32).map(Value::Int32).collect();
        in_null[n_len - 1] = Value::Null;
        assert!(matches!(
            eval_scalar("ARRAY_CONTAINS", &[ih, th.clone()], &rc),
            Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::UndefinedFunction,
                ..
            })
        ));
        assert!(matches!(
            eval_scalar("ARRAY_CONTAINS", &[th, i32_arr(in_null)], &rc),
            Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::UndefinedFunction,
                ..
            })
        ));
    }

    // Decimal[] vs Float64[] falls back cleanly (exact safe_sql_cmp semantics).
    let dh = dec_arr(
        (0..40i128)
            .map(|i| Value::from_decimal(Decimal::new(i, 0).unwrap()))
            .collect(),
    );
    let fn_vals = f64_arr((0..20).map(|i| Value::float(i as f64)).collect());
    assert_eq!(
        eval_scalar("ARRAY_CONTAINS", &[dh, fn_vals], &rc).unwrap(),
        Value::Bool(true)
    );

    // Distinct EnumTypeIds must NOT enter the hash fast path and must error.
    let e1 = EnumTypeId::new(1);
    let e2 = EnumTypeId::new(2);
    let ea1 = Value::Array(
        ArrayVal::from_1d(
            ArrayElemType::Enum(e1),
            &(0..40i64)
                .map(|i| Value::Enum(EnumVal::new(e1, i)))
                .collect::<Vec<_>>(),
        )
        .unwrap(),
    );
    let ea2 = Value::Array(
        ArrayVal::from_1d(
            ArrayElemType::Enum(e2),
            &(0..20i64)
                .map(|i| Value::Enum(EnumVal::new(e2, i)))
                .collect::<Vec<_>>(),
        )
        .unwrap(),
    );
    assert!(matches!(
        eval_scalar("ARRAY_CONTAINS", &[ea1, ea2], &rc),
        Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::UndefinedFunction,
            ..
        })
    ));

    // Cooperative cancellation on both small inner loop and large hash-set path.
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
        fn time_zone(&self) -> &rizzdb_core::TimeZone {
            &rizzdb_core::TimeZone::UTC
        }
        fn is_read_only(&self) -> bool {
            false
        }
        fn enum_def(
            &self,
            _id: rizzdb_core::EnumTypeId,
        ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
            None
        }
        fn random_u64(&self) -> u64 {
            rizzdb_core::ctx::default_random_u64()
        }
        fn hash_seed(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    let small_h = i32_arr(
        (0..30i32)
            .collect::<Vec<_>>()
            .into_iter()
            .map(Value::Int32)
            .collect(),
    );
    let small_n = i32_arr(
        (1000..1015i32)
            .collect::<Vec<_>>()
            .into_iter()
            .map(Value::Int32)
            .collect(),
    );
    let c_small = CancelAfter {
        limit: 4,
        polls: AtomicU64::new(0),
    };
    assert!(matches!(
        eval_scalar("ARRAY_CONTAINS", &[small_h, small_n], &c_small),
        Err(Error::QueryCancelled { .. })
    ));

    let big_h = i32_arr((0..1024i32).map(Value::Int32).collect());
    let big_n = i32_arr((0..256i32).map(Value::Int32).collect());
    let c_big = CancelAfter {
        limit: 5,
        polls: AtomicU64::new(0),
    };
    assert!(matches!(
        eval_scalar("ARRAY_CONTAINS", &[big_h, big_n], &c_big),
        Err(Error::QueryCancelled { .. })
    ));
}

#[test]
fn scalar_array_json_regex_and_wave1_respect_tight_memory_budgets() {
    use rizzdb_core::Json;
    use rizzdb_core::array_val::ArrayVal;
    use rizzdb_core::types::{ArrayElemType, Date, Interval};

    let arr_h = Value::Array(
        ArrayVal::from_1d(
            ArrayElemType::Int32,
            &(0..128i32).map(Value::Int32).collect::<Vec<_>>(),
        )
        .unwrap(),
    );
    let arr_n = Value::Array(
        ArrayVal::from_1d(
            ArrayElemType::Int32,
            &(0..32i32).map(Value::Int32).collect::<Vec<_>>(),
        )
        .unwrap(),
    );
    let text_keys = Value::Array(
        ArrayVal::from_1d(
            ArrayElemType::Text,
            &(0..40)
                .map(|i| Value::text(&format!("key_{i:04}")))
                .collect::<Vec<_>>(),
        )
        .unwrap(),
    );
    let mut obj_str = String::from("{");
    for i in 0..80 {
        if i > 0 {
            obj_str.push(',');
        }
        obj_str.push_str(&format!(r#""k{i}":{i}"#));
    }
    obj_str.push_str(r#","n":null}"#);
    let j_obj = Value::Json(Json::parse(&obj_str).unwrap());
    let j_small = Value::Json(Json::parse(r#"{"k0":0}"#).unwrap());
    let one_key =
        Value::Array(ArrayVal::from_1d(ArrayElemType::Text, &[Value::text("k0")]).unwrap());

    let tight = TrackedRes::new(256);

    // Array decode & TrackedHashSet fast path.
    assert!(matches!(
        eval_scalar("ARRAY_CONTAINS", &[arr_h.clone(), arr_n.clone()], &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        eval_scalar("ARRAY_CONTAINED", &[arr_n, arr_h], &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));

    // extract_text_array & JSONB ops.
    assert!(matches!(
        eval_scalar(
            "JSONB_EXISTS_ANY",
            &[j_small.clone(), text_keys.clone()],
            &tight
        ),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        eval_scalar(
            "JSONB_DELETE_ARRAY",
            &[j_small.clone(), text_keys.clone()],
            &tight
        ),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        eval_scalar("JSONB_PATH_EXTRACT", &[j_small, text_keys.clone()], &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        eval_scalar("JSONB_STRIP_NULLS", std::slice::from_ref(&j_obj), &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        eval_scalar("JSONB_CONCAT", &[j_obj.clone(), j_obj.clone()], &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        eval_scalar(
            "JSONB_SET",
            &[
                j_obj.clone(),
                one_key.clone(),
                Value::Json(Json::parse("9").unwrap())
            ],
            &tight
        ),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        eval_scalar("JSONB_DELETE", &[j_obj.clone(), Value::text("k0")], &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        eval_scalar("JSONB_DELETE_PATH", &[j_obj.clone(), one_key], &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        eval_scalar("JSONB_CONTAINS", &[j_obj.clone(), j_obj.clone()], &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        eval_scalar("JSONB_EXISTS", &[j_obj, Value::text("k0")], &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        eval_scalar("TO_JSONB", &[text_keys], &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));

    // Non-ASCII case-insensitive regex.
    let non_ascii = Value::text(&"É".repeat(128));
    assert!(matches!(
        eval_scalar("PG_REGEX_IMATCH", &[non_ascii, Value::text("é")], &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));

    // Wave-1 functions: REGEXP_REPLACE, REGEXP_MATCH, pg_regexp_matches, TO_CHAR, LPAD/RPAD,
    // INITCAP, TRANSLATE, FORMAT.
    assert!(matches!(
        eval_scalar(
            "REGEXP_REPLACE",
            &[
                Value::text(&"a".repeat(64)),
                Value::text("a"),
                Value::text(&"\\&".repeat(16)),
                Value::text("g"),
            ],
            &tight
        ),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        eval_scalar(
            "REGEXP_MATCH",
            &[Value::text(&"x".repeat(64)), Value::text("(x+)")],
            &tight
        ),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        pg_regexp_matches(&tight, &"a".repeat(64), "(a)", Some("g")),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        eval_scalar(
            "TO_CHAR",
            &[
                Value::from_date(Date::from_ymd(2026, 12, 30).unwrap()),
                Value::text(&"J".repeat(50)),
            ],
            &tight
        ),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        eval_scalar(
            "TO_CHAR",
            &[
                Value::Interval(Interval::new(1, 2, 3_600_000_000)),
                Value::text(&"YYYY".repeat(25)),
            ],
            &tight
        ),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        eval_scalar(
            "TO_CHAR",
            &[Value::Int64(12), Value::text(&"9".repeat(30))],
            &tight
        ),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        eval_scalar(
            "LPAD",
            &[
                Value::text("x"),
                Value::Int64(10),
                Value::text(&"é".repeat(64))
            ],
            &tight
        ),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        eval_scalar(
            "RPAD",
            &[Value::text(&"a".repeat(512)), Value::Int64(300)],
            &tight
        ),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        eval_scalar("INITCAP", &[Value::text(&"é".repeat(64))], &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        eval_scalar(
            "TRANSLATE",
            &[
                Value::text("abc"),
                Value::text(&"a".repeat(64)),
                Value::text("b")
            ],
            &tight
        ),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        eval_scalar("FORMAT", &[Value::text("%500s"), Value::text("hi")], &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight.used(), 0);

    // split_part negative index preserves left-to-right overlapping delimiter matching.
    let rc = Unmetered { micros: 0 };
    assert_eq!(
        eval_scalar(
            "SPLIT_PART",
            &[Value::text("aaa"), Value::text("aa"), Value::Int64(-1)],
            &rc
        )
        .unwrap(),
        Value::text("a")
    );
    assert_eq!(
        eval_scalar(
            "SPLIT_PART",
            &[Value::text("aaa"), Value::text("aa"), Value::Int64(-2)],
            &rc
        )
        .unwrap(),
        Value::text("")
    );
}

#[test]
fn review_regressions_json_escape_odd_cancel_and_decimal_float_parity() {
    use rizzdb_core::Json;
    use rizzdb_core::array_val::ArrayVal;
    use rizzdb_core::types::{ArrayElemType, Date, Decimal, Interval};
    use std::sync::atomic::{AtomicU64, Ordering};

    let rc = Unmetered { micros: 0 };

    // 1. Decimal[] vs Float64[] precision-loss parity: safe_sql_cmp rounds 10^19 + 1 to 1e19
    //    (Equal -> true), whereas SqlSetKey compares exact values (false). Arrays exceed the
    //    hash-set threshold (h >= 32, n >= 16) to prove can_use_hash_contains falls back.
    let big_dec = Value::from_decimal(Decimal::new(10_000_000_000_000_000_001i128, 0).unwrap());
    let mut d_vals: Vec<Value> = (0..40i128)
        .map(|i| Value::from_decimal(Decimal::new(i, 0).unwrap()))
        .collect();
    d_vals[0] = big_dec;
    let mut f_vals: Vec<Value> = (0..20).map(|i| Value::float(i as f64)).collect();
    f_vals[0] = Value::float(1e19);
    let dh = Value::Array(
        ArrayVal::from_1d(
            ArrayElemType::Decimal {
                precision: 25,
                scale: 0,
            },
            &d_vals,
        )
        .unwrap(),
    );
    let fn_arr = Value::Array(ArrayVal::from_1d(ArrayElemType::Float64, &f_vals).unwrap());
    assert_eq!(
        eval_scalar("ARRAY_CONTAINS", &[dh, fn_arr], &rc).unwrap(),
        Value::Bool(true)
    );

    // 2. JSON 6x control-character escaping under tight budget and 16 MiB cap pre-allocation.
    let ctrl_64 = Value::text(&"\x01".repeat(64));
    let ctrl_path_64 = Value::Array(
        ArrayVal::from_1d(ArrayElemType::Text, std::slice::from_ref(&ctrl_64)).unwrap(),
    );
    let empty_obj = Value::Json(Json::parse("{}").unwrap());
    let one_json = Value::Json(Json::parse("1").unwrap());
    let tight_128 = TrackedRes::new(128);
    assert!(matches!(
        eval_scalar("TO_JSONB", std::slice::from_ref(&ctrl_64), &tight_128),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert!(matches!(
        eval_scalar(
            "JSONB_SET",
            &[empty_obj.clone(), ctrl_path_64, one_json.clone()],
            &tight_128
        ),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight_128.used(), 0);

    // Interval JSON representation exceeds 32 B and is covered by the widened 80 B estimate.
    let tight_40 = TrackedRes::new(40);
    let iv = Value::Interval(Interval::new(12, 34, 5_678_901_234));
    assert!(matches!(
        eval_scalar("TO_JSONB", std::slice::from_ref(&iv), &tight_40),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight_40.used(), 0);

    // 3M control bytes expand to ~18 MiB (> MAX_SCALAR_STRING_BYTES) and fail before allocating.
    let ctrl_3m = Value::text(&"\x01".repeat(3_000_000));
    let ctrl_path_3m = Value::Array(
        ArrayVal::from_1d(ArrayElemType::Text, std::slice::from_ref(&ctrl_3m)).unwrap(),
    );
    assert!(matches!(
        eval_scalar("TO_JSONB", std::slice::from_ref(&ctrl_3m), &rc),
        Err(Error::MemoryBudgetExceeded {
            budget: MAX_SCALAR_STRING_BYTES,
            ..
        })
    ));
    assert!(matches!(
        eval_scalar("JSONB_SET", &[empty_obj, ctrl_path_3m, one_json], &rc),
        Err(Error::MemoryBudgetExceeded {
            budget: MAX_SCALAR_STRING_BYTES,
            ..
        })
    ));
    assert!(matches!(
        eval_scalar("JSONB_BUILD_ARRAY", std::slice::from_ref(&ctrl_3m), &rc),
        Err(Error::MemoryBudgetExceeded { used, budget })
            if used > MAX_SCALAR_STRING_BYTES && budget == MAX_SCALAR_STRING_BYTES - 1
    ));
    assert!(matches!(
        eval_scalar("JSONB_BUILD_OBJECT", &[Value::text("k"), ctrl_3m], &rc),
        Err(Error::MemoryBudgetExceeded { used, budget })
            if used > MAX_SCALAR_STRING_BYTES && budget == MAX_SCALAR_STRING_BYTES - 5
    ));
    assert!(matches!(
        eval_scalar(
            "JSONB_BUILD_ARRAY",
            std::slice::from_ref(&ctrl_64),
            &tight_128
        ),
        Err(Error::MemoryBudgetExceeded { budget: 128, .. })
    ));
    assert!(matches!(
        eval_scalar(
            "JSONB_BUILD_OBJECT",
            &[Value::text("k"), ctrl_64],
            &tight_128
        ),
        Err(Error::MemoryBudgetExceeded { budget: 128, .. })
    ));
    assert_eq!(tight_128.used(), 0);

    // Float64 fixed-point formatting reaches 327 B (`-5e-324`), Bytes encodes `"\\x"` (5 B),
    // and Array punctuation (`[`, `,`, `]`) is reserved byte-for-byte.
    assert!(matches!(
        eval_scalar("TO_JSONB", &[Value::float(-5e-324_f64)], &tight_128),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight_128.used(), 0);

    let tight_4 = TrackedRes::new(4);
    assert!(matches!(
        eval_scalar("TO_JSONB", &[Value::bytes(&[][..])], &tight_4),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight_4.used(), 0);

    let null_arr = Value::Array(
        ArrayVal::from_1d(
            ArrayElemType::Text,
            &[Value::Null, Value::Null, Value::Null],
        )
        .unwrap(),
    );
    let tight_12 = TrackedRes::new(12);
    assert!(matches!(
        eval_scalar("TO_JSONB", &[null_arr], &tight_12),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight_12.used(), 0);

    let empty_str_arr = Value::Array(
        ArrayVal::from_1d(
            ArrayElemType::Text,
            &[Value::text(""), Value::text(""), Value::text("")],
        )
        .unwrap(),
    );
    let tight_9 = TrackedRes::new(9);
    assert!(matches!(
        eval_scalar("TO_JSONB", &[empty_str_arr], &tight_9),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight_9.used(), 0);

    // JSONB_DELETE_IDX tight-budget coverage in rizzdb-funcs.
    let arr_json = Value::Json(
        Json::parse(&format!(
            "[{}]",
            (0..100)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(",")
        ))
        .unwrap(),
    );
    assert!(matches!(
        eval_scalar("JSONB_DELETE_IDX", &[arr_json, Value::Int64(0)], &tight_128),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight_128.used(), 0);

    // Empty-fill LPAD reserves output copy bytes.
    assert!(matches!(
        eval_scalar(
            "LPAD",
            &[
                Value::text(&"a".repeat(256)),
                Value::Int64(512),
                Value::text("")
            ],
            &tight_128
        ),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight_128.used(), 0);

    // 3. Odd-stride cancellation in datetime_fmt (including FM/TM loops), eval_format, and
    //    eval_translate inner lookup loop.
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
        fn time_zone(&self) -> &rizzdb_core::TimeZone {
            &rizzdb_core::TimeZone::UTC
        }
        fn is_read_only(&self) -> bool {
            false
        }
        fn enum_def(
            &self,
            _id: rizzdb_core::EnumTypeId,
        ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
            None
        }
        fn random_u64(&self) -> u64 {
            rizzdb_core::ctx::default_random_u64()
        }
        fn hash_seed(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    let d = Value::from_date(Date::from_ymd(2026, 12, 30).unwrap());
    let quoted_odd = Value::text(&format!("\"{}\"", "é".repeat(1000)));
    let fm_run = Value::text(&"FM".repeat(1000));
    let yyyy_odd = Value::text(&format!("a{}", "YYYY".repeat(1000)));
    let fmt_odd = Value::text(&format!("a{}", "é".repeat(1000)));
    for (func, args, limit) in [
        ("TO_CHAR", vec![d.clone(), yyyy_odd.clone()], 3),
        ("TO_CHAR", vec![d.clone(), fm_run.clone()], 3),
        ("TO_CHAR", vec![d, quoted_odd.clone()], 3),
        ("TO_CHAR", vec![iv.clone(), yyyy_odd], 3),
        ("TO_CHAR", vec![iv.clone(), fm_run], 3),
        ("TO_CHAR", vec![iv, quoted_odd.clone()], 3),
        ("TO_DATE", vec![Value::text("x"), quoted_odd], 3),
        ("FORMAT", vec![fmt_odd], 3),
        (
            "TRANSLATE",
            vec![
                Value::text(&"z".repeat(200)),
                Value::text(&"a".repeat(200)),
                Value::text("b"),
            ],
            4,
        ),
    ] {
        let c = CancelAfter {
            limit,
            polls: AtomicU64::new(0),
        };
        assert!(
            matches!(
                eval_scalar(func, &args, &c),
                Err(Error::QueryCancelled { .. })
            ),
            "{func} should cancel promptly on odd-stride/inner loop"
        );
    }
}

#[test]
fn quote_ident_and_format_i_delegate_and_meter_before_alloc() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct BudgetRes {
        budget: usize,
        used: AtomicUsize,
    }
    impl Resources for BudgetRes {
        fn check_cancel(&self) -> Result<()> {
            Ok(())
        }
        fn reserve(&self, bytes: usize) -> Result<()> {
            let prev = self.used.fetch_add(bytes, Ordering::Relaxed);
            if prev.saturating_add(bytes) > self.budget {
                self.used.fetch_sub(bytes, Ordering::Relaxed);
                return Err(Error::MemoryBudgetExceeded {
                    used: prev.saturating_add(bytes),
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
        fn time_zone(&self) -> &rizzdb_core::TimeZone {
            &rizzdb_core::TimeZone::UTC
        }
        fn is_read_only(&self) -> bool {
            false
        }
        fn enum_def(
            &self,
            _id: rizzdb_core::EnumTypeId,
        ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
            None
        }
        fn random_u64(&self) -> u64 {
            rizzdb_core::ctx::default_random_u64()
        }
        fn hash_seed(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    let rc = Unmetered { micros: 0 };
    for (input, expected) in [
        ("users", "users"),
        ("select", "\"select\""),
        ("column", "\"column\""),
        ("system_user", "\"system_user\""),
        ("a\"b", "\"a\"\"b\""),
        ("a.b", "\"a.b\""),
        ("a\nb", "\"a\nb\""),
        ("café", "\"café\""),
        ("", "\"\""),
    ] {
        assert_eq!(
            eval_scalar("QUOTE_IDENT", &[Value::text(input)], &rc).unwrap(),
            Value::text(expected),
            "QUOTE_IDENT({input:?})"
        );
        assert_eq!(
            eval_scalar("FORMAT", &[Value::text("%I"), Value::text(input)], &rc).unwrap(),
            Value::text(expected),
            "FORMAT('%I', {input:?})"
        );
    }
    assert_eq!(
        eval_scalar("QUOTE_IDENT", &[Value::Null], &rc).unwrap(),
        Value::Null
    );
    assert_eq!(
        eval_scalar("QUOTE_IDENT", &[Value::Int64(123)], &rc).unwrap(),
        Value::text("\"123\"")
    );

    let quotes_heavy = Value::text(&"\"".repeat(500));
    let tight = BudgetRes {
        budget: 600,
        used: AtomicUsize::new(0),
    };
    assert!(matches!(
        eval_scalar("QUOTE_IDENT", std::slice::from_ref(&quotes_heavy), &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight.used.load(Ordering::Relaxed), 0);
    assert!(matches!(
        eval_scalar("FORMAT", &[Value::text("%I"), quotes_heavy], &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight.used.load(Ordering::Relaxed), 0);

    // FORMAT('%L') parity (NULL, single quotes, backslashes) and pre-reserve metering.
    assert_eq!(
        eval_scalar("FORMAT", &[Value::text("%L"), Value::Null], &rc).unwrap(),
        Value::text("NULL")
    );
    assert_eq!(
        eval_scalar("FORMAT", &[Value::text("%L"), Value::text("o'hare")], &rc).unwrap(),
        Value::text("'o''hare'")
    );
    assert_eq!(
        eval_scalar("FORMAT", &[Value::text("%L"), Value::text("a\\b'c")], &rc).unwrap(),
        Value::text("E'a\\\\b''c'")
    );
    let sq_heavy = Value::text(&"'".repeat(500));
    assert!(matches!(
        eval_scalar("FORMAT", &[Value::text("%L"), sq_heavy], &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight.used.load(Ordering::Relaxed), 0);
}

#[test]
fn to_char_decimal_scaling_avoids_pow_overflow_and_saturation() {
    use rizzdb_core::Decimal;
    use rizzdb_core::ctx::Unmetered;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct BudgetRes {
        budget: usize,
        used: AtomicUsize,
    }
    impl Resources for BudgetRes {
        fn check_cancel(&self) -> Result<()> {
            Ok(())
        }
        fn reserve(&self, bytes: usize) -> Result<()> {
            let prev = self.used.fetch_add(bytes, Ordering::Relaxed);
            if prev.saturating_add(bytes) > self.budget {
                self.used.fetch_sub(bytes, Ordering::Relaxed);
                return Err(Error::MemoryBudgetExceeded {
                    used: prev.saturating_add(bytes),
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
        fn time_zone(&self) -> &rizzdb_core::TimeZone {
            &rizzdb_core::TimeZone::UTC
        }
        fn is_read_only(&self) -> bool {
            false
        }
        fn enum_def(
            &self,
            _id: rizzdb_core::EnumTypeId,
        ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
            None
        }
        fn random_u64(&self) -> u64 {
            rizzdb_core::ctx::default_random_u64()
        }
        fn hash_seed(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    let rc = Unmetered { micros: 0 };

    // 39, 50, and 100 fractional digits must never overflow 10^diff.
    for n in [39usize, 50, 100] {
        let fmt = format!("9.{}", "9".repeat(n));
        let expected = format!(" 1.{}", "0".repeat(n));
        let got = eval_scalar(
            "TO_CHAR",
            &[
                Value::from_decimal(Decimal::new(1, 0).unwrap()),
                Value::text(&fmt),
            ],
            &rc,
        )
        .unwrap();
        assert_eq!(got, Value::text(&expected), "n={n}");
    }

    // 30-digit decimal with 20 fractional digits must remain exact (no i128::MAX saturation).
    let big = 123_456_789_012_345_678_901_234_567_890_i128;
    let fmt = format!("{}.{}", "9".repeat(30), "9".repeat(20));
    let expected = format!(" {big}.{}", "0".repeat(20));
    assert_eq!(
        eval_scalar(
            "TO_CHAR",
            &[
                Value::from_decimal(Decimal::new(big, 0).unwrap()),
                Value::text(&fmt)
            ],
            &rc,
        )
        .unwrap(),
        Value::text(&expected)
    );

    // Rounding when sc > target (including near u128::MAX precision).
    assert_eq!(
        eval_scalar(
            "TO_CHAR",
            &[
                Value::from_decimal(Decimal::new(12_345, 3).unwrap()),
                Value::text("FM99.99"),
            ],
            &rc,
        )
        .unwrap(),
        Value::text("12.35")
    );

    // V-shifted decimal where sc < 0 must append integer zeros without saturating.
    let v_fmt = format!("FM{}V{}", "9".repeat(30), "9".repeat(15));
    let v_expected = format!("{big}{}", "0".repeat(15));
    assert_eq!(
        eval_scalar(
            "TO_CHAR",
            &[
                Value::from_decimal(Decimal::new(big, 0).unwrap()),
                Value::text(&v_fmt)
            ],
            &rc,
        )
        .unwrap(),
        Value::text(&v_expected)
    );

    // Tight budget must fail cleanly with MemoryBudgetExceeded and zero leaked bytes.
    let tight = BudgetRes {
        budget: 100,
        used: AtomicUsize::new(0),
    };
    let big_fmt = format!("9.{}", "9".repeat(200));
    assert!(matches!(
        eval_scalar(
            "TO_CHAR",
            &[
                Value::from_decimal(Decimal::new(1, 0).unwrap()),
                Value::text(&big_fmt),
            ],
            &tight,
        ),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight.used.load(Ordering::Relaxed), 0);
}

#[test]
fn non_ascii_lower_upper_reserves_3x_expansion() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct BudgetRes {
        budget: usize,
        used: AtomicUsize,
    }
    impl Resources for BudgetRes {
        fn check_cancel(&self) -> Result<()> {
            Ok(())
        }
        fn reserve(&self, bytes: usize) -> Result<()> {
            let prev = self.used.fetch_add(bytes, Ordering::Relaxed);
            if prev.saturating_add(bytes) > self.budget {
                self.used.fetch_sub(bytes, Ordering::Relaxed);
                return Err(Error::MemoryBudgetExceeded {
                    used: prev.saturating_add(bytes),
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
        fn time_zone(&self) -> &rizzdb_core::TimeZone {
            &rizzdb_core::TimeZone::UTC
        }
        fn is_read_only(&self) -> bool {
            false
        }
        fn enum_def(
            &self,
            _id: rizzdb_core::EnumTypeId,
        ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
            None
        }
        fn random_u64(&self) -> u64 {
            rizzdb_core::ctx::default_random_u64()
        }
        fn hash_seed(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    // "İ" is 2 UTF-8 bytes and lowercases to 3 bytes; "ß" is 2 bytes and uppercases to "SS" (2 bytes,
    // still charged 3x worst-case UTF-8 expansion). Budget fits 1x (200) but rejects 3x (600).
    let input = "İ".repeat(100);
    assert_eq!(input.len(), 200);
    let tight = BudgetRes {
        budget: 250,
        used: AtomicUsize::new(0),
    };
    assert!(matches!(
        eval_scalar("LOWER", std::slice::from_ref(&Value::text(&input)), &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight.used.load(Ordering::Relaxed), 0);

    let tight_upper = BudgetRes {
        budget: 250,
        used: AtomicUsize::new(0),
    };
    let input_upper = "ß".repeat(100);
    assert_eq!(input_upper.len(), 200);
    assert!(matches!(
        eval_scalar("UPPER", &[Value::text(&input_upper)], &tight_upper),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight_upper.used.load(Ordering::Relaxed), 0);
}

#[test]
fn between_json_rejection_and_non_utc_tz_comparisons() {
    use rizzdb_core::array_val::ArrayVal;
    use rizzdb_core::types::{ArrayElemType, Date, TimestampMicros};
    use rizzdb_core::{Json, TimeZone};

    struct TzRes(TimeZone);
    impl Resources for TzRes {
        fn check_cancel(&self) -> Result<()> {
            Ok(())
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
        fn time_zone(&self) -> &TimeZone {
            &self.0
        }
        fn is_read_only(&self) -> bool {
            false
        }
        fn enum_def(
            &self,
            _id: rizzdb_core::EnumTypeId,
        ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
            None
        }
        fn random_u64(&self) -> u64 {
            rizzdb_core::ctx::default_random_u64()
        }
        fn hash_seed(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    let utc = Unmetered { micros: 0 };
    let tokyo = TzRes(TimeZone::parse("Asia/Tokyo").unwrap());
    let ny = TzRes(TimeZone::parse("America/New_York").unwrap());

    // 1. Runtime Value::Json rejection in PG_BETWEEN and PG_BETWEEN_SYMMETRIC (any operand slot,
    //    even when peer operands are NULL).
    let j1 = Value::Json(Json::parse("1").unwrap());
    let j2 = Value::Json(Json::parse("2").unwrap());
    let j3 = Value::Json(Json::parse("3").unwrap());
    for fname in ["PG_BETWEEN", "PG_BETWEEN_SYMMETRIC"] {
        for args in [
            [j2.clone(), j1.clone(), j3.clone()],
            [j1.clone(), Value::Null, Value::Null],
            [Value::Null, j1.clone(), Value::Null],
            [Value::Null, Value::Null, j1.clone()],
        ] {
            assert!(
                matches!(
                    eval_scalar(fname, &args, &utc),
                    Err(Error::InvalidQuery { ref message, .. })
                        if message == "Json supports only = and <>"
                ),
                "{fname} should reject runtime Value::Json"
            );
        }
    }

    // 2. Non-UTC rc.time_zone() respected by PG_BETWEEN_SYMMETRIC, PG_BETWEEN, NULLIF,
    //    IS_DISTINCT_FROM, IS_NOT_DISTINCT_FROM, PG_IN_LIST, PG_CMP_ANY_LIST, GREATEST, LEAST,
    //    and ARRAY_CONTAINS (including large-array hash-fallback path).
    // 2024-01-01 09:30:00 JST == 2024-01-01 00:30:00+00 UTC.
    let ts_jst = Value::Timestamp(TimestampMicros::parse("2024-01-01 09:30:00").unwrap());
    let tz_00 = Value::Timestamptz(TimestampMicros::parse_pg_tz("2024-01-01 00:00:00+00").unwrap());
    let tz_01 = Value::Timestamptz(TimestampMicros::parse_pg_tz("2024-01-01 01:00:00+00").unwrap());
    assert_eq!(
        eval_scalar(
            "PG_BETWEEN_SYMMETRIC",
            &[ts_jst.clone(), tz_01.clone(), tz_00.clone()],
            &tokyo
        )
        .unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        eval_scalar(
            "PG_BETWEEN_SYMMETRIC",
            &[ts_jst.clone(), tz_01.clone(), tz_00.clone()],
            &utc
        )
        .unwrap(),
        Value::Bool(false)
    );
    assert_eq!(
        eval_scalar(
            "PG_BETWEEN",
            &[ts_jst.clone(), tz_00.clone(), tz_01],
            &tokyo
        )
        .unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        eval_scalar(
            "PG_BETWEEN",
            &[
                ts_jst,
                tz_00,
                Value::Timestamptz(TimestampMicros::parse_pg_tz("2024-01-01 01:00:00+00").unwrap())
            ],
            &utc
        )
        .unwrap(),
        Value::Bool(false)
    );

    // 2024-01-01 in America/New_York == 2024-01-01 05:00:00+00 UTC.
    let d = Value::from_date(Date::from_ymd(2024, 1, 1).unwrap());
    let tz_05 = Value::Timestamptz(TimestampMicros::parse_pg_tz("2024-01-01 05:00:00+00").unwrap());
    let tz_03 = Value::Timestamptz(TimestampMicros::parse_pg_tz("2024-01-01 03:00:00+00").unwrap());
    let tz_06 = Value::Timestamptz(TimestampMicros::parse_pg_tz("2024-01-01 06:00:00+00").unwrap());
    assert_eq!(
        eval_scalar("NULLIF", &[d.clone(), tz_05.clone()], &ny).unwrap(),
        Value::Null
    );
    assert_eq!(
        eval_scalar("NULLIF", &[d.clone(), tz_05.clone()], &utc).unwrap(),
        d
    );
    assert_eq!(
        eval_scalar("IS_DISTINCT_FROM", &[d.clone(), tz_05.clone()], &ny).unwrap(),
        Value::Bool(false)
    );
    assert_eq!(
        eval_scalar("IS_NOT_DISTINCT_FROM", &[d.clone(), tz_05.clone()], &ny).unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        eval_scalar(
            "PG_IN_LIST",
            &[d.clone(), tz_03.clone(), tz_05.clone()],
            &ny
        )
        .unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        eval_scalar(
            "PG_CMP_ANY_LIST",
            &[Value::text("="), d.clone(), tz_05.clone()],
            &ny
        )
        .unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        eval_scalar("GREATEST", &[d.clone(), tz_03.clone()], &ny).unwrap(),
        d
    );
    assert_eq!(eval_scalar("LEAST", &[d.clone(), tz_06], &ny).unwrap(), d);

    // Large Date[] @> Timestamptz[] (>= 32 x >= 16) must bypass UTC SqlSetKey hash path under NY.
    let hay: Vec<Value> = (1..=40)
        .map(|day| {
            let m = if day <= 31 { 1 } else { 2 };
            let dd = if day <= 31 { day } else { day - 31 };
            Value::from_date(Date::from_ymd(2024, m, dd).unwrap())
        })
        .collect();
    let needle: Vec<Value> = (1..=16)
        .map(|day| {
            let s = format!("2024-01-{day:02} 05:00:00+00");
            Value::Timestamptz(TimestampMicros::parse_pg_tz(&s).unwrap())
        })
        .collect();
    let h_arr = Value::Array(ArrayVal::from_1d(ArrayElemType::Date, &hay).unwrap());
    let n_arr = Value::Array(ArrayVal::from_1d(ArrayElemType::Timestamptz, &needle).unwrap());
    assert_eq!(
        eval_scalar("ARRAY_CONTAINS", &[h_arr.clone(), n_arr.clone()], &ny).unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        eval_scalar("ARRAY_CONTAINS", &[h_arr, n_arr], &utc).unwrap(),
        Value::Bool(false)
    );
}

#[test]
fn to_char_to_date_to_timestamp_multibyte_utf8_no_panic() {
    use rizzdb_core::types::{Date, Decimal, Interval, TimestampMicros};

    let rc = Unmetered { micros: 0 };
    let d = Value::from_date(Date::from_ymd(2024, 3, 15).unwrap());
    let ts = Value::from_timestamp(
        TimestampMicros::parse_pg("2024-03-15 14:30:45.123456").unwrap(),
        false,
    );
    let tstz = Value::from_timestamp(
        TimestampMicros::parse_pg_tz("2024-03-15 14:30:45+00").unwrap(),
        true,
    );
    let iv = Value::Interval(Interval::new(14, 5, 3_661_000_000));

    // Exact 1-line SQL reproducers that previously panicked on non-char-boundary &str slicing.
    let num_fmts = [
        "€",
        "€€",
        "€9.99",
        "9€9",
        "FM€",
        "\"€\"99",
        "😀99.9",
        "é€😀",
    ];
    for fmt in num_fmts {
        for v in [
            Value::Int64(1),
            Value::float(1.5),
            Value::float(f64::INFINITY),
            Value::float(f64::NAN),
            Value::Decimal(Decimal::parse("12.34", 2).unwrap()),
        ] {
            let _ = eval_scalar("TO_CHAR", &[v, Value::text(fmt)], &rc);
        }
    }
    // Non-finite float after V multiplier must not stuff "inf" into digit slots.
    assert_eq!(
        eval_scalar(
            "TO_CHAR",
            &[Value::float(1e305), Value::text("9V99999999")],
            &rc
        )
        .unwrap(),
        Value::text("Infinity")
    );

    let dch_fmts = [
        "€",
        "€€",
        "YYYY€",
        "YYYY€€",
        "FM€",
        "TM€",
        "DD€",
        "YYYY\"€\"MM\\€DD",
        "HH24:MI:SS😀",
    ];
    for fmt in dch_fmts {
        for v in [&d, &ts, &tstz, &iv] {
            let _ = eval_scalar("TO_CHAR", &[v.clone(), Value::text(fmt)], &rc);
        }
    }

    let parse_cases = [
        ("2024", "€"),
        ("2024", "FX€"),
        ("€€€", "MONTH"),
        ("😀", "MON"),
        ("€", "AM"),
        ("€€", "A.M."),
        ("€", "TZH"),
        ("+€", "OF"),
        ("2024-€-15", "YYYY-€-DD"),
        ("2024-€-15", "FXYYYY-€-DD"),
        ("2024-\"€\"-15", "YYYY-\"€\"-DD"),
    ];
    for (inp, fmt) in parse_cases {
        let _ = eval_scalar("TO_DATE", &[Value::text(inp), Value::text(fmt)], &rc);
        let _ = eval_scalar("TO_TIMESTAMP", &[Value::text(inp), Value::text(fmt)], &rc);
    }

    // Deterministic multibyte UTF-8 alphabet sweep across all parser/formatter paths.
    let pieces = [
        "€", "😀", "é", "İ", "中", "FM", "FX", "TM", "TH", "th", "EEEE", "MI", "PL", "SG", "PR",
        "YYYY", "MONTH", "MON", "AM", "A.M.", "OF", "TZH", "\"", "\\", "9", "0", ".", "V", " ",
        "-", "+", ":",
    ];
    let mut state = 0x51a7_9f3c_u64;
    let mut next_u64 = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for _ in 0..256 {
        let mut s1 = String::new();
        let mut s2 = String::new();
        let len1 = (next_u64() % 6) as usize;
        let len2 = (next_u64() % 6) as usize;
        for _ in 0..len1 {
            s1.push_str(pieces[(next_u64() as usize) % pieces.len()]);
        }
        for _ in 0..len2 {
            s2.push_str(pieces[(next_u64() as usize) % pieces.len()]);
        }
        let _ = eval_scalar("TO_CHAR", &[Value::Int64(42), Value::text(&s1)], &rc);
        let _ = eval_scalar("TO_CHAR", &[d.clone(), Value::text(&s1)], &rc);
        let _ = eval_scalar("TO_CHAR", &[iv.clone(), Value::text(&s1)], &rc);
        let _ = eval_scalar("TO_DATE", &[Value::text(&s2), Value::text(&s1)], &rc);
        let _ = eval_scalar("TO_TIMESTAMP", &[Value::text(&s2), Value::text(&s1)], &rc);
    }
}
