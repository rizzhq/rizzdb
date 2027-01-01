//! Binder helpers for user-defined `ENUM` casts and built-in enum introspection functions
//! (`enum_first`, `enum_last`, `enum_range`; `docs/internals/sql-and-types.md`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use super::*;
use crate::parser::SqlCastTarget;

impl<'a, C: CatalogLookup> SqlBinder<'a, C> {
    /// Resolves a parsed [`SqlCastTarget`] (built-in or user-defined enum) to a concrete
    /// [`CastTarget`], recording [`ViewDep::Enum`] when a user-defined enum is referenced.
    pub(super) fn resolve_sql_cast_target(&mut self, target: &SqlCastTarget) -> Result<CastTarget> {
        match target {
            SqlCastTarget::Builtin(ct) => Ok(ct.clone()),
            SqlCastTarget::UserDefined { name, array_dims } => {
                let def = self.catalog.resolve_enum(name).ok_or_else(|| {
                    Error::query_error(
                        rizzdb_core::QueryErrorKind::UndefinedObject,
                        format!("type \"{}\" does not exist", name.display_sql()),
                    )
                })?;
                self.record_dep(ViewDep::Enum { id: def.id });
                Ok(CastTarget::scalar(DataType::Enum(def.id)).with_array_dims(*array_dims))
            }
        }
    }

    /// Folds an untyped string literal or empty `ARRAY[]` cast to `DataType::Enum` or
    /// `DataType::Array(ArrayElemType::Enum)` into a concrete typed [`TypedExpr::Literal`] at bind
    /// time so index/zone-map pushdowns and static label validation apply immediately.
    pub(super) fn try_fold_enum_cast(
        &self,
        inner: &TypedExpr,
        target: &CastTarget,
    ) -> Result<Option<TypedExpr>> {
        let out_dt = target.output_data_type();
        match (inner, out_dt) {
            (TypedExpr::Literal(Value::Text(s), _), DataType::Enum(id)) => {
                let def = self
                    .catalog
                    .enum_def(id)
                    .ok_or_else(|| Error::InvalidValue {
                        message: format!("unknown enum type id {}", id.get()),
                    })?;
                let v = def.parse_value(s)?;
                Ok(Some(TypedExpr::Literal(v, ExprType::Known(out_dt))))
            }
            (
                TypedExpr::Literal(Value::Text(s), _),
                DataType::Array(elem @ rizzdb_core::ArrayElemType::Enum(_)),
            ) => {
                let arr = rizzdb_core::ArrayVal::parse_pg_text_with_enums(
                    elem,
                    s,
                    &rizzdb_core::TimeZone::UTC,
                    &|id| self.catalog.enum_def(id),
                )?;
                Ok(Some(TypedExpr::Literal(
                    Value::Array(arr),
                    ExprType::Known(out_dt),
                )))
            }
            (
                TypedExpr::Func { name, args, .. },
                DataType::Array(elem @ rizzdb_core::ArrayElemType::Enum(_)),
            ) if name == "PG_ARRAY" && args.is_empty() => {
                let arr = rizzdb_core::ArrayVal::empty(elem);
                Ok(Some(TypedExpr::Literal(
                    Value::Array(arr),
                    ExprType::Known(out_dt),
                )))
            }
            _ => Ok(None),
        }
    }

    /// Binds PostgreSQL's `enum_first(anyenum)`, `enum_last(anyenum)`, and
    /// `enum_range(anyenum [, anyenum])`, returning `Ok(Some(expr))` when `name` is one of them.
    pub(super) fn try_bind_enum_builtin(
        &mut self,
        name: &str,
        bound_args: &mut Vec<TypedExpr>,
    ) -> Result<Option<TypedExpr>> {
        match name {
            "ENUM_FIRST" | "ENUM_LAST" => {
                if bound_args.len() != 1 {
                    return Err(Error::query_error(
                        rizzdb_core::QueryErrorKind::UndefinedFunction,
                        format!(
                            "function {}() requires 1 argument",
                            name.to_ascii_lowercase()
                        ),
                    ));
                }
                let Some(DataType::Enum(id)) = bound_args[0].data_type() else {
                    return Err(Error::query_error(
                        rizzdb_core::QueryErrorKind::UndefinedFunction,
                        format!(
                            "function {}({}) does not exist",
                            name.to_ascii_lowercase(),
                            bound_args[0]
                                .data_type()
                                .map_or("unknown", DataType::pg_type_name)
                        ),
                    ));
                };
                self.record_dep(ViewDep::Enum { id });
                let args = vec![
                    TypedExpr::Literal(
                        Value::Int64(i64::from(id.get())),
                        ExprType::Known(DataType::Int64),
                    ),
                    bound_args.remove(0),
                ];
                Ok(Some(TypedExpr::Func {
                    name: name.to_owned(),
                    args,
                    ty: ExprType::Known(DataType::Enum(id)),
                }))
            }
            "ENUM_RANGE" => match bound_args.len() {
                1 => {
                    let Some(DataType::Enum(id)) = bound_args[0].data_type() else {
                        return Err(Error::query_error(
                            rizzdb_core::QueryErrorKind::UndefinedFunction,
                            format!(
                                "function enum_range({}) does not exist",
                                bound_args[0]
                                    .data_type()
                                    .map_or("unknown", DataType::pg_type_name)
                            ),
                        ));
                    };
                    self.record_dep(ViewDep::Enum { id });
                    let args = vec![
                        TypedExpr::Literal(
                            Value::Int64(i64::from(id.get())),
                            ExprType::Known(DataType::Int64),
                        ),
                        bound_args.remove(0),
                    ];
                    Ok(Some(TypedExpr::Func {
                        name: "ENUM_RANGE_ALL".to_owned(),
                        args,
                        ty: ExprType::Known(DataType::Array(rizzdb_core::ArrayElemType::Enum(id))),
                    }))
                }
                2 => {
                    let (l, r) = bound_args.split_at_mut(1);
                    coerce_untyped_cmp_pair(&mut l[0], &mut r[0], self.catalog)?;
                    let id = match (bound_args[0].data_type(), bound_args[1].data_type()) {
                        (Some(DataType::Enum(a)), Some(DataType::Enum(b))) if a == b => a,
                        (Some(DataType::Enum(a)), None) | (None, Some(DataType::Enum(a))) => a,
                        (a, b) => {
                            return Err(Error::query_error(
                                rizzdb_core::QueryErrorKind::UndefinedFunction,
                                format!(
                                    "function enum_range({}, {}) does not exist",
                                    a.map_or("unknown", DataType::pg_type_name),
                                    b.map_or("unknown", DataType::pg_type_name)
                                ),
                            ));
                        }
                    };
                    self.record_dep(ViewDep::Enum { id });
                    let hi = bound_args.pop().expect("len == 2");
                    let lo = bound_args.pop().expect("len == 2");
                    Ok(Some(TypedExpr::Func {
                        name: "ENUM_RANGE".to_owned(),
                        args: vec![
                            TypedExpr::Literal(
                                Value::Int64(i64::from(id.get())),
                                ExprType::Known(DataType::Int64),
                            ),
                            lo,
                            hi,
                        ],
                        ty: ExprType::Known(DataType::Array(rizzdb_core::ArrayElemType::Enum(id))),
                    }))
                }
                _ => Err(Error::query_error(
                    rizzdb_core::QueryErrorKind::UndefinedFunction,
                    "function enum_range requires 1 or 2 arguments".to_owned(),
                )),
            },
            _ => Ok(None),
        }
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use std::sync::Arc;

    use rizzdb_core::{
        ArrayElemType, DataType, EnumDef, EnumPlacement, EnumTypeId, Error, QueryErrorKind, Result,
        TableDef, TableId, ViewDep,
    };

    use super::{BindMode, SqlBinder};
    use crate::CatalogLookup;
    use crate::limits::Limit;
    use crate::parser::{Statement, parse_sql_counting_params};
    use crate::utility::{AlterTypeOp, Utility};

    fn parse_stmt(sql: &str) -> Statement {
        parse_sql_counting_params(sql, Limit::Tokens.max())
            .expect("parse")
            .0
    }

    struct TestEnumCatalog {
        enums: Vec<Arc<EnumDef>>,
    }

    impl CatalogLookup for TestEnumCatalog {
        fn table_id(&self, name: &rizzdb_core::ParsedObjectName) -> Result<TableId> {
            Err(Error::UnknownTableName {
                name: name.display_sql(),
            })
        }

        fn table_def(&self, table: TableId) -> Result<Arc<TableDef>> {
            Err(Error::UnknownTable { table })
        }

        fn resolve_enum(&self, name: &rizzdb_core::ParsedObjectName) -> Option<Arc<EnumDef>> {
            self.enums
                .iter()
                .find(|e| {
                    name.schema.as_deref().is_none_or(|s| s == e.schema_name())
                        && e.local_name().eq_ignore_ascii_case(&name.name)
                })
                .cloned()
        }

        fn enum_def(&self, id: EnumTypeId) -> Option<Arc<EnumDef>> {
            self.enums.iter().find(|e| e.id == id).cloned()
        }
    }

    fn catalog() -> TestEnumCatalog {
        TestEnumCatalog {
            enums: vec![
                Arc::new(
                    EnumDef::new(
                        EnumTypeId::new(0),
                        rizzdb_core::ObjectName::in_public("mood"),
                        &["sad", "ok", "happy"],
                    )
                    .expect("mood"),
                ),
                Arc::new(
                    EnumDef::new(
                        EnumTypeId::new(1),
                        rizzdb_core::ObjectName::in_public("color"),
                        &["red", "green", "blue"],
                    )
                    .expect("color"),
                ),
            ],
        }
    }

    #[test]
    fn parse_enum_ddl_variants() {
        use rizzdb_core::ParsedObjectName;
        match parse_stmt("CREATE TYPE app.mood AS ENUM ('sad', 'ok', 'happy')") {
            Statement::Utility(Utility::CreateTypeEnum { name, labels }) => {
                assert_eq!(name, ParsedObjectName::qualified("app", "mood"));
                assert_eq!(labels, vec!["sad", "ok", "happy"]);
            }
            other => panic!("unexpected {other:?}"),
        }
        match parse_stmt("CREATE TYPE empty_e AS ENUM ()") {
            Statement::Utility(Utility::CreateTypeEnum { name, labels }) => {
                assert_eq!(name, ParsedObjectName::unqualified("empty_e"));
                assert!(labels.is_empty());
            }
            other => panic!("unexpected {other:?}"),
        }
        match parse_stmt("ALTER TYPE mood ADD VALUE IF NOT EXISTS 'meh' BEFORE 'ok'") {
            Statement::Utility(Utility::AlterType { name, op }) => {
                assert_eq!(name, ParsedObjectName::unqualified("mood"));
                assert_eq!(
                    op,
                    AlterTypeOp::AddValue {
                        label: "meh".to_owned(),
                        placement: EnumPlacement::Before("ok".to_owned()),
                        if_not_exists: true,
                    }
                );
            }
            other => panic!("unexpected {other:?}"),
        }
        match parse_stmt("ALTER TYPE mood RENAME VALUE 'ok' TO 'fine'") {
            Statement::Utility(Utility::AlterType { name, op }) => {
                assert_eq!(name, ParsedObjectName::unqualified("mood"));
                assert_eq!(
                    op,
                    AlterTypeOp::RenameValue {
                        old_label: "ok".to_owned(),
                        new_label: "fine".to_owned(),
                    }
                );
            }
            other => panic!("unexpected {other:?}"),
        }
        match parse_stmt("ALTER TYPE mood RENAME TO feeling") {
            Statement::Utility(Utility::AlterType { name, op }) => {
                assert_eq!(name, ParsedObjectName::unqualified("mood"));
                assert_eq!(
                    op,
                    AlterTypeOp::RenameTo {
                        new_name: "feeling".to_owned(),
                    }
                );
            }
            other => panic!("unexpected {other:?}"),
        }
        match parse_stmt("DROP TYPE IF EXISTS mood, color CASCADE") {
            Statement::Utility(Utility::DropType {
                names,
                if_exists,
                cascade,
            }) => {
                assert_eq!(
                    names,
                    vec![
                        ParsedObjectName::unqualified("mood"),
                        ParsedObjectName::unqualified("color"),
                    ]
                );
                assert!(if_exists);
                assert!(cascade);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn bind_enum_casts_introspection_and_cross_enum_rejection() {
        let cat = catalog();
        let bind_ok = |sql: &str| {
            let Statement::Select(q) = parse_stmt(sql) else {
                panic!("expected select");
            };
            let mut binder = SqlBinder::new(&cat, BindMode::Strict);
            binder.enable_view_capture();
            let bound = binder.bind_select(&q, &mut []).unwrap();
            let (deps, _) = binder.take_view_capture();
            (bound, deps)
        };

        let (bound, deps) = bind_ok(
            "SELECT 'sad'::mood, enum_first(NULL::mood), enum_range('sad'::mood, 'happy'::mood)",
        );
        assert_eq!(
            bound.projections[0].expr.data_type(),
            Some(DataType::Enum(EnumTypeId::new(0)))
        );
        assert_eq!(
            bound.projections[1].expr.data_type(),
            Some(DataType::Enum(EnumTypeId::new(0)))
        );
        assert_eq!(
            bound.projections[2].expr.data_type(),
            Some(DataType::Array(ArrayElemType::Enum(EnumTypeId::new(0))))
        );
        assert!(deps.contains(&ViewDep::Enum {
            id: EnumTypeId::new(0)
        }));

        // Cross-enum comparison fails with 42883 (UndefinedFunction).
        let Statement::Select(q) = parse_stmt("SELECT 'sad'::mood = 'red'::color") else {
            panic!("expected select");
        };
        let err = SqlBinder::new(&cat, BindMode::Strict)
            .bind_select(&q, &mut [])
            .unwrap_err();
        assert!(
            matches!(
                err,
                Error::InvalidQuery {
                    kind: QueryErrorKind::UndefinedFunction,
                    ..
                }
            ),
            "expected UndefinedFunction, got {err:?}"
        );

        // Invalid enum label literal fails at bind time with 22P02 (InvalidValue).
        let Statement::Select(q) = parse_stmt("SELECT 'angry'::mood") else {
            panic!("expected select");
        };
        let err = SqlBinder::new(&cat, BindMode::Strict)
            .bind_select(&q, &mut [])
            .unwrap_err();
        assert!(
            matches!(err, Error::InvalidValue { .. }),
            "expected InvalidValue, got {err:?}"
        );
    }
}
