use super::*;
use crate::QueryCtx;
use rizzdb_sql::{ColumnBinding, ExprType, ScopeId, SlotId, TypedExpr};

fn or_eq_chain(dt: DataType, lits: &[Value]) -> TypedExpr {
    let col = ColumnBinding {
        scope: ScopeId(0),
        slot: SlotId(0),
        depth: 0,
        data_type: dt,
    };
    let mut iter = lits.iter().map(|v| {
        let ty = DataType::of_literal(v).map_or(ExprType::Null, ExprType::Known);
        TypedExpr::Cmp {
            op: CmpOp::Eq,
            lhs: Box::new(TypedExpr::Column(col)),
            rhs: Box::new(TypedExpr::Literal(v.clone(), ty)),
        }
    });
    let first = iter.next().expect("non-empty");
    iter.fold(first, |a, b| TypedExpr::Or(Box::new(a), Box::new(b)))
}

#[test]
fn in_int_lits_covers_int16_int32_int64_and_preserves_nulls() {
    let ctx = QueryCtx::new(0, 0);
    let env = Env {
        params: crate::expr::EnvRef::Borrowed(&[]),
        rc: &ctx,
        catalog_funcs: None,
        scans: crate::expr::EnvRef::Borrowed(&[]),
        cte_tables: None,
        init_plans: None,
    };
    // >16 literals exercise the sorted binary-search branch; duplicates and out-of-range
    // i64 values are handled cleanly without narrowing overflow.
    let mut lits: Vec<Value> = (0..25).map(|i| Value::Int32(i * 2)).collect();
    lits.push(Value::Int32(4));
    lits.push(Value::Int64(i64::from(i32::MAX) + 1));

    for (dt, col) in [
        (
            DataType::Int16,
            Column::typed(
                DataType::Int16,
                ColumnVec::Int16(vec![0, 3, 4, 48, 0]),
                vec![true, true, true, true, false],
            ),
        ),
        (
            DataType::Int32,
            Column::typed(
                DataType::Int32,
                ColumnVec::Int32(vec![0, 3, 4, 48, 0]),
                vec![true, true, true, true, false],
            ),
        ),
        (
            DataType::Int64,
            Column::typed(
                DataType::Int64,
                ColumnVec::Int64(vec![0, 3, 4, 48, 0]),
                vec![true, true, true, true, false],
            ),
        ),
    ] {
        let expr = or_eq_chain(dt, &lits);
        let compiled = compile_typed_expr(&expr).expect("compile");
        assert!(
            matches!(compiled, CompiledExpr::InIntLits { col: 0, ref lits } if lits.len() == 26),
            "expected InIntLits for {dt:?}, got {compiled:?}"
        );
        let batch = ResultBatch::new(vec![col]);
        let out = eval_column(&compiled, &batch, &env).expect("eval");
        let got: Vec<Value> = (0..5).map(|i| out.get(i)).collect();
        assert_eq!(
            got,
            vec![
                Value::Bool(true),
                Value::Bool(false),
                Value::Bool(true),
                Value::Bool(true),
                Value::Null,
            ]
        );
    }

    // Presence of NULL in the IN list must not lower to InIntLits (preserves 3VL).
    let with_null = or_eq_chain(DataType::Int32, &[Value::Int32(1), Value::Null]);
    assert!(try_compile_in_or_chain(&with_null).is_none());
}

#[test]
fn vectorized_int16_int32_float32_arith_neg_cmp_and_errors() {
    let ctx = QueryCtx::new(0, 0);
    let env = Env {
        params: crate::expr::EnvRef::Borrowed(&[]),
        rc: &ctx,
        catalog_funcs: None,
        scans: crate::expr::EnvRef::Borrowed(&[]),
        cte_tables: None,
        init_plans: None,
    };
    let col_expr = |slot: usize, dt: DataType| {
        TypedExpr::Column(ColumnBinding {
            scope: ScopeId(0),
            slot: SlotId(slot),
            depth: 0,
            data_type: dt,
        })
    };
    let lit_expr = |v: Value| {
        let dt = DataType::of_literal(&v).expect("non-null");
        TypedExpr::Literal(v, ExprType::Known(dt))
    };

    // Int16: (a + 3) < 10 and -a
    let batch16 = ResultBatch::new(vec![Column::typed(
        DataType::Int16,
        ColumnVec::Int16(vec![2, 10, 0]),
        vec![true, true, false],
    )]);
    let add16 = TypedExpr::BinOp {
        op: SqlArithOp::Add,
        lhs: Box::new(col_expr(0, DataType::Int16)),
        rhs: Box::new(lit_expr(Value::Int16(3))),
        ty: ExprType::Known(DataType::Int16),
    };
    let cmp16 = TypedExpr::Cmp {
        op: CmpOp::Lt,
        lhs: Box::new(add16),
        rhs: Box::new(lit_expr(Value::Int16(10))),
    };
    let compiled = compile_typed_expr(&cmp16).expect("compile int16");
    assert!(!compiled.is_row(), "Int16 cmp/binop should be vectorized");
    let out = eval_column(&compiled, &batch16, &env).expect("eval int16");
    let got: Vec<Value> = (0..3).map(|i| out.get(i)).collect();
    assert_eq!(
        got,
        vec![Value::Bool(true), Value::Bool(false), Value::Null]
    );

    // Int32: col % 7, col <> lit, and i32::MIN % -1 == 0
    let batch32 = ResultBatch::new(vec![Column::typed(
        DataType::Int32,
        ColumnVec::Int32(vec![i32::MIN, 15, 0]),
        vec![true, true, false],
    )]);
    let mod32 = TypedExpr::BinOp {
        op: SqlArithOp::Mod,
        lhs: Box::new(col_expr(0, DataType::Int32)),
        rhs: Box::new(lit_expr(Value::Int32(-1))),
        ty: ExprType::Known(DataType::Int32),
    };
    let compiled = compile_typed_expr(&mod32).expect("compile int32");
    assert!(!compiled.is_row(), "Int32 mod should be vectorized");
    let out = eval_column(&compiled, &batch32, &env).expect("eval int32");
    assert_eq!(out.get(0), Value::Int32(0));
    assert_eq!(out.get(1), Value::Int32(0));
    assert_eq!(out.get(2), Value::Null);

    let neg32 = TypedExpr::Neg {
        expr: Box::new(col_expr(0, DataType::Int32)),
        ty: ExprType::Known(DataType::Int32),
    };
    let compiled_neg = compile_typed_expr(&neg32).expect("compile neg32");
    assert!(!compiled_neg.is_row());
    assert!(matches!(
        eval_column(&compiled_neg, &batch32, &env),
        Err(Error::NumericOverflow)
    ));

    // Float32: a * b and -a
    let batchf32 = ResultBatch::new(vec![
        Column::typed(
            DataType::Float32,
            ColumnVec::Float32(vec![F32::new(1.5), F32::new(-2.0), F32::new(0.0)]),
            vec![true, true, false],
        ),
        Column::typed(
            DataType::Float32,
            ColumnVec::Float32(vec![F32::new(2.0), F32::new(3.0), F32::new(1.0)]),
            vec![true, true, true],
        ),
    ]);
    let mulf32 = TypedExpr::BinOp {
        op: SqlArithOp::Mul,
        lhs: Box::new(col_expr(0, DataType::Float32)),
        rhs: Box::new(col_expr(1, DataType::Float32)),
        ty: ExprType::Known(DataType::Float32),
    };
    let compiled = compile_typed_expr(&mulf32).expect("compile f32");
    assert!(!compiled.is_row(), "Float32 mul should be vectorized");
    let out = eval_column(&compiled, &batchf32, &env).expect("eval f32");
    assert_eq!(out.get(0), Value::float32(3.0));
    assert_eq!(out.get(1), Value::float32(-6.0));
    assert_eq!(out.get(2), Value::Null);
}

#[test]
fn depth_10_000_eval_and_compiled_drop_never_overflow_stack() {
    let depth = 10_000usize;
    let deep_typed = (0..depth).fold(
        TypedExpr::Literal(Value::Bool(true), ExprType::Known(DataType::Bool)),
        |acc, _| TypedExpr::Not(Box::new(acc)),
    );
    let ctx = QueryCtx::new(0, 0);
    let env = Env {
        params: crate::expr::EnvRef::Borrowed(&[]),
        rc: &ctx,
        catalog_funcs: None,
        scans: crate::expr::EnvRef::Borrowed(&[]),
        cte_tables: None,
        init_plans: None,
    };

    // Row evaluator hits DepthBudget cleanly.
    let row_err = crate::expr::eval_row(&deep_typed, &[], &[], &env);
    assert!(
        matches!(row_err, Err(Error::InvalidQuery { ref message, .. }) if message.contains("depth")),
        "10k-deep TypedExpr eval_row must hit DepthBudget, got {row_err:?}"
    );

    // Vector compiler refuses to compile or clone a 10k-deep tree without overflowing.
    assert!(
        compile_typed_expr(&deep_typed).is_none(),
        "10k-deep TypedExpr must not compile or clone into CompiledExpr::Row"
    );
    let batch = ResultBatch::new(vec![Column::typed(
        DataType::Int64,
        ColumnVec::Int64(vec![1]),
        vec![true],
    )]);

    // Programmatic 10k-deep CompiledExpr tree hits eval_column DepthBudget and drops iteratively
    // on a 64 KiB stack.
    let deep_compiled = (0..depth).fold(
        CompiledExpr::Lit {
            val: Value::Bool(true),
            dt: DataType::Bool,
        },
        |acc, _| CompiledExpr::Not(Box::new(acc)),
    );
    assert!(!deep_compiled.may_error());
    let vec_err = eval_column(&deep_compiled, &batch, &env);
    assert!(
        matches!(vec_err, Err(Error::InvalidQuery { ref message, .. }) if message.contains("depth")),
        "10k-deep CompiledExpr eval_column must hit DepthBudget, got {vec_err:?}"
    );

    #[allow(clippy::disallowed_methods)]
    std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(move || {
            drop(deep_typed);
            drop(deep_compiled);
        })
        .expect("spawn")
        .join()
        .expect("10k-deep TypedExpr and CompiledExpr must drop on a 64 KiB stack");
}
